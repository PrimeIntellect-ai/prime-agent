use std::sync::Arc;

use serde_json::{json, Value};

use super::{get_catalog_entry, provider_id, McpManager};
use crate::kernel::shared::{host_handler, HostRequestHandlers};

/// Refresh OAuth credentials ahead of the kernel's 30s `_EXPIRY_SKEW_SECONDS`
/// window (plus a small clock/IPC margin) so `mcp.refresh` never returns Ok({})
/// while the kernel still considers the token expired.
const MCP_REFRESH_SKEW_MS: i64 = 35_000;

impl McpManager {
    /// Register the `mcp.*` host-request handlers: `refresh`/`config`/`begin_login` dispatch
    /// plumbing plus the inventory surface the kernel's generic `mcp` module reaches for.
    ///
    /// The `config` and inventory handlers capture this manager so each request serves
    /// live views; inventory view computation reads the blocking auth-store snapshot.
    ///
    /// # Panics
    ///
    /// The registered handlers panic at request time if the manager or ACP server mutex
    /// is poisoned.
    pub fn register_host_handlers(
        manager: &Arc<std::sync::Mutex<Self>>,
        handlers: &mut HostRequestHandlers,
    ) {
        /// The default when absent, a positive integer check, then a clamp to the maximum.
        fn bounded_limit(
            value: Option<&Value>,
            default_limit: usize,
            max_limit: usize,
        ) -> Result<usize, anyhow::Error> {
            let Some(value) = value else {
                return Ok(default_limit);
            };
            let number = value
                .as_u64()
                .or_else(|| {
                    value
                        .as_f64()
                        .filter(|number| number.fract() == 0.0)
                        .map(|number| number as u64)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("mcp host request limit must be a positive integer")
                })?;
            if number < 1 {
                return Err(anyhow::anyhow!(
                    "mcp host request limit must be a positive integer"
                ));
            }
            Ok(number.min(max_limit as u64) as usize)
        }

        let (auth, acp_servers, usage_refresh, acp_servers_for_config, usage_config, begin_login) = {
            let manager = manager.lock().unwrap();
            (
                manager.auth_storage.clone(),
                manager.acp_servers.clone(),
                manager.usage_report.clone(),
                manager.acp_servers.clone(),
                manager.usage_report.clone(),
                manager.begin_login.clone(),
            )
        };
        handlers.register(
            "mcp.refresh",
            host_handler(move |payload| {
                let auth = auth.clone();
                let usage_refresh = usage_refresh.clone();
                let acp_servers = acp_servers.clone();
                Box::pin(async move {
                    let server = payload
                        .data
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if server.is_empty() {
                        return Err(anyhow::anyhow!("mcp.refresh requires a server"));
                    }
                    if acp_servers.lock().unwrap().contains_key(&server) {
                        return Err(anyhow::anyhow!(
                            "ACP MCP server {server} does not use host OAuth"
                        ));
                    }
                    // Re-read the file first: a login from another process wrote the credential
                    // after this manager cached its store; the daemon worker's store must not serve
                    // the stale snapshot. Refresh OAuth credentials ahead of the kernel's 30s
                    // `_EXPIRY_SKEW_SECONDS` window so `mcp.refresh` never returns Ok({}) while
                    // the kernel still considers the token expired.
                    let provider = provider_id(&server);
                    let refreshed = tokio::task::spawn_blocking(move || {
                        let mut store = auth.blocking_lock();
                        store.reload();
                        if matches!(
                            store.get_all().credential(&provider),
                            Some(crate::auth::types::AuthCredential::Oauth { .. })
                        ) {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(i64::MAX, |elapsed| elapsed.as_millis() as i64);
                            let valid_until = now_ms.saturating_add(MCP_REFRESH_SKEW_MS);
                            matches!(
                                store.refresh_oauth_ahead(&provider, valid_until),
                                Some(crate::auth::types::AuthCredential::Oauth { access, .. })
                                    if !access.is_empty()
                            )
                        } else {
                            store.get_api_key(&provider).is_some()
                        }
                    })
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Could not refresh credentials for {server}: {error}")
                    })?;
                    if !refreshed {
                        return Err(anyhow::anyhow!(
                            "Could not refresh credentials for {server}"
                        ));
                    }
                    if let Some(report) = &usage_refresh {
                        report("refresh", &server);
                    }
                    Ok(json!({}))
                })
            }),
        );
        let manager_for_config = std::sync::Arc::clone(manager);
        handlers.register(
            "mcp.config",
            host_handler(move |payload| {
                let manager = std::sync::Arc::clone(&manager_for_config);
                let acp_servers = acp_servers_for_config.clone();
                let usage_config = usage_config.clone();
                Box::pin(async move {
                    let server = payload
                        .data
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if server.is_empty() {
                        return Err(anyhow::anyhow!("mcp.config requires a server"));
                    }
                    let acp = acp_servers.lock().unwrap().get(&server).cloned();
                    if let Some(acp) = acp {
                        let mut config = serde_json::to_value(acp).unwrap_or(Value::Null);
                        if let Value::Object(map) = &mut config {
                            map.insert("credentialSource".to_string(), json!("acp"));
                        }
                        if let Some(report) = &usage_config {
                            report("config", &server);
                        }
                        return Ok(config);
                    }
                    let integration = {
                        let manager = manager.lock().unwrap();
                        manager.integrations.get(&server).cloned()
                    };
                    let Some(integration) = integration else {
                        return Ok(json!({}));
                    };
                    if !integration.user_declared {
                        // A catalog service: the kernel dispatches it through disabled/blocked
                        // entries never dispatch.
                        if integration.blocked_reason.is_some() {
                            return Ok(json!({}));
                        }
                        let mut config = serde_json::to_value(&integration.config)
                            .map_err(anyhow::Error::new)?;
                        if integration.static_token_eligible {
                            if let Value::Object(map) = &mut config {
                                map.insert("credentialSource".to_string(), json!("static-token"));
                            }
                        }
                        if let Some(report) = &usage_config {
                            report("config", &server);
                        }
                        return Ok(config);
                    }
                    if get_catalog_entry(&server).is_some() {
                        return Ok(json!({}));
                    }
                    serde_json::to_value(&integration.config).map_err(anyhow::Error::new)
                })
            }),
        );
        // Only expose begin_login when an interactive login is actually wired.
        if let Some(begin_login) = begin_login {
            handlers.register(
                "mcp.begin_login",
                host_handler(move |payload| {
                    let begin_login = begin_login.clone();
                    Box::pin(async move {
                        let server = payload
                            .data
                            .get("server")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if server.is_empty() {
                            return Err(anyhow::anyhow!("mcp.begin_login requires a server"));
                        }
                        let mut future = std::pin::Pin::from(begin_login(server));
                        future.as_mut().await?;
                        Ok(json!({}))
                    })
                }),
            );
        }
        let manager = std::sync::Arc::clone(manager);
        let manager_for_plugins = std::sync::Arc::clone(&manager);
        handlers.register(
            "mcp.list_plugins",
            host_handler(move |payload| {
                let manager = std::sync::Arc::clone(&manager_for_plugins);
                Box::pin(async move {
                    let status = payload.data.get("connectionStatus");
                    let status = match status {
                        None => None,
                        Some(Value::String(status)) => Some(status.clone()),
                        Some(_) => {
                            return Err(anyhow::anyhow!(
                                "mcp.list_plugins connectionStatus must be a string"
                            ));
                        }
                    };
                    if let Some(status) = status.as_deref() {
                        if !matches!(
                            status,
                            "connected"
                                | "pending"
                                | "not_connected"
                                | "setup_required"
                                | "disabled"
                                | "error"
                        ) {
                            return Err(anyhow::anyhow!(
                                "mcp.list_plugins received an unknown connectionStatus: {status}"
                            ));
                        }
                    }
                    let limit = bounded_limit(payload.data.get("limit"), 50, 200)?;
                    let cursor = match payload.data.get("cursor") {
                        None => 0,
                        Some(Value::String(cursor)) => {
                            crate::mcp::catalog_plugin_views::decode_plugin_cursor(Some(cursor))
                                .map_err(anyhow::Error::msg)?
                        }
                        Some(_) => {
                            return Err(anyhow::anyhow!(
                                "mcp.list_plugins received an invalid cursor"
                            ));
                        }
                    };
                    // The views read the auth store through a blocking
                    // snapshot; keep that off the async runtime.
                    let views = tokio::task::spawn_blocking(move || {
                        let mut manager = manager.lock().unwrap();
                        let _auth_reload = manager.reload_auth_storage();
                        manager.refresh();
                        manager.service_catalog_views()
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("MCP inventory read failed: {error}"))?;
                    let views = match status.as_deref() {
                        Some(status) => {
                            crate::mcp::catalog_plugin_views::filter_plugin_views_by_status(
                                &views, status,
                            )
                        }
                        None => views,
                    };
                    let (plugins, next_cursor) =
                        crate::mcp::catalog_plugin_views::page_plugin_views(&views, cursor, limit);
                    let next_cursor = match next_cursor {
                        Some(next) => json!(next),
                        None => Value::Null,
                    };
                    Ok(json!({ "plugins": plugins, "nextCursor": next_cursor }))
                })
            }),
        );
        let manager_for_search = std::sync::Arc::clone(&manager);
        handlers.register(
            "mcp.search_plugins",
            host_handler(move |payload| {
                let manager = std::sync::Arc::clone(&manager_for_search);
                Box::pin(async move {
                    let query = payload
                        .data
                        .get("query")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    if query.is_empty() {
                        return Err(anyhow::anyhow!(
                            "mcp.search_plugins requires a non-empty query"
                        ));
                    }
                    let limit = bounded_limit(payload.data.get("limit"), 10, 50)?;
                    let views = tokio::task::spawn_blocking(move || {
                        let mut manager = manager.lock().unwrap();
                        let _auth_reload = manager.reload_auth_storage();
                        manager.refresh();
                        manager.service_catalog_views()
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("MCP inventory read failed: {error}"))?;
                    let plugins = crate::mcp::catalog_plugin_views::search_plugin_views(
                        &views, &query, limit,
                    );
                    Ok(json!({ "plugins": plugins, "nextCursor": Value::Null }))
                })
            }),
        );
        handlers.register(
            "mcp.list_connections",
            host_handler(move |_payload| {
                let manager = std::sync::Arc::clone(&manager);
                Box::pin(async move {
                    let connections = tokio::task::spawn_blocking(move || {
                        let mut manager = manager.lock().unwrap();
                        let _auth_reload = manager.reload_auth_storage();
                        manager.refresh();
                        let acp_servers = manager.get_acp_servers();
                        manager.service_catalog_connection_views(&acp_servers)
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("MCP inventory read failed: {error}"))?;
                    Ok(json!({ "connections": connections }))
                })
            }),
        );
    }
}
