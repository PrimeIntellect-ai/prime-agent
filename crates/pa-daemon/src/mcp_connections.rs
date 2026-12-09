use serde_json::{json, Value};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

impl Worker {
    pub(crate) async fn handle_get_mcp_connections(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("get_mcp_connections") {
            return response;
        }
        let Some(manager) = self.engine.acp_mcp_manager() else {
            return response_failure(
                None,
                "get_mcp_connections",
                "MCP connections are not available in this session",
                None,
            );
        };
        let roster_manager = std::sync::Arc::clone(&manager);
        let (roster, services, credentials, diagnostics) =
            match tokio::task::spawn_blocking(move || {
                let mut manager = roster_manager.lock().unwrap();
                let _auth_reload = manager.reload_auth_storage();
                manager.refresh();
                (
                    manager.connection_roster(),
                    manager.service_catalog_views(),
                    manager.api_key_credential_views(),
                    manager.service_catalog_diagnostics().to_vec(),
                )
            })
            .await
            {
                Ok(read) => read,
                Err(error) => {
                    return response_failure(
                        None,
                        "get_mcp_connections",
                        &format!("MCP roster read failed: {error}"),
                        None,
                    );
                }
            };
        let connections: Vec<Value> = roster
            .into_iter()
            .map(|entry| serde_json::to_value(&entry).unwrap_or(Value::Null))
            .collect();
        let services = serde_json::to_value(&services).unwrap_or(Value::Array(Vec::new()));
        let credentials = serde_json::to_value(&credentials).unwrap_or(Value::Array(Vec::new()));
        response_success(
            None,
            "get_mcp_connections",
            Some(json!({
                "connections": connections,
                "services": services,
                "credentials": credentials,
                "catalogDiagnostics": diagnostics,
            })),
        )
    }

    pub(crate) async fn handle_set_mcp_static_token(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_mcp_static_token") {
            return response;
        }
        let Some(server) = payload.get("server").and_then(Value::as_str) else {
            return response_failure(
                None,
                "set_mcp_static_token",
                "set_mcp_static_token requires a server",
                None,
            );
        };
        let Some(token) = payload.get("token").and_then(Value::as_str) else {
            return response_failure(
                None,
                "set_mcp_static_token",
                "set_mcp_static_token requires a token",
                None,
            );
        };
        let Some(manager) = self.engine.acp_mcp_manager() else {
            return response_failure(
                None,
                "set_mcp_static_token",
                "MCP connections are not available in this session",
                None,
            );
        };
        let inputs = {
            let manager = manager.lock().unwrap();
            manager.paste_install_inputs(server)
        };
        let install = match inputs {
            Ok(inputs) => pa_core::mcp::install_static_token(inputs, token).await,
            Err(message) => Err(message),
        };
        if install.is_ok() {
            let manager = manager.lock().unwrap();
            manager.note_usage("paste-install", server);
        }
        match install {
            Ok(outcome) => response_success(
                None,
                "set_mcp_static_token",
                Some(json!({
                    "server": server,
                    "endpoint": outcome.endpoint,
                    "verified": outcome.verified,
                    "toolCount": outcome.tool_count,
                    "error": outcome.error,
                })),
            ),
            Err(message) => response_failure(None, "set_mcp_static_token", &message, None),
        }
    }

    pub(crate) async fn handle_remove_mcp_connection(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("remove_mcp_connection") {
            return response;
        }
        let Some(server) = payload.get("server").and_then(Value::as_str) else {
            return response_failure(
                None,
                "remove_mcp_connection",
                "remove_mcp_connection requires a server",
                None,
            );
        };
        let Some(manager) = self.engine.acp_mcp_manager() else {
            return response_failure(
                None,
                "remove_mcp_connection",
                "MCP connections are not available in this session",
                None,
            );
        };
        let handles = {
            let manager = manager.lock().unwrap();
            manager.connection_handles()
        };
        match pa_core::mcp::remove_mcp_connection(&handles, server).await {
            Ok(removed) => response_success(
                None,
                "remove_mcp_connection",
                Some(json!({ "server": server, "removed": removed })),
            ),
            Err(message) => response_failure(None, "remove_mcp_connection", &message, None),
        }
    }
}
