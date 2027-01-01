use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use super::{
    connection_store, get_catalog_entry, is_generic_server_name, manager_catalog, provider_id,
    remote_source, AcpMcpServerConfig, BeginLoginFn, McpConnectionEntry, McpManager,
    McpManagerOptions, McpOAuth, McpServerConfig, McpServerStatus, McpUsageReporter,
    ResolvedIntegration, UserServersFn, BUILTIN_MCP_CATALOG,
};
use crate::auth::manager::AuthStorage;

impl McpManager {
    /// Set the telemetry usage reporter. Must run before
    /// [`McpManager::register_host_handlers`] so the handlers capture it.
    pub fn set_usage_report(&mut self, reporter: Option<McpUsageReporter>) {
        self.usage_report = reporter;
    }
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Self {
        let agent_dir = options.agent_dir;
        let connection_store = std::sync::Arc::new(std::sync::Mutex::new(match &agent_dir {
            Some(dir) => {
                connection_store::McpConnectionStore::open(dir.join("mcp-connections.json"))
            }
            None => connection_store::McpConnectionStore::in_memory(),
        }));
        let remote_source = options.remote_source.or_else(|| {
            agent_dir.as_ref().map(|dir| {
                let dir = dir.clone();
                Box::new(move || remote_source::remote_plugins_snapshot(&dir))
                    as manager_catalog::RemoteCatalogSourceFn
            })
        });
        let mut manager = Self {
            auth_storage: Arc::new(tokio::sync::Mutex::new(options.auth_storage)),
            get_user_servers: options.get_user_servers,
            begin_login: options.begin_login,
            agent_dir,
            get_catalog_sources: options.get_catalog_sources,
            remote_source,
            probe_override: options.probe_override,
            usage_report: None,
            integrations: HashMap::new(),
            service_catalog: crate::mcp::service_catalog::McpCatalogResolution::default(),
            catalog_available: false,
            connection_store,
            acp_servers: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            acp_owner_id: std::sync::Mutex::new(None),
        };
        manager.resolve_integrations();
        manager
    }

    /// Re-read settings and re-resolve integrations; call after a reload.
    pub fn refresh(&mut self) {
        self.resolve_integrations();
    }

    /// Reload the shared auth store (blocking lock, never on the async
    /// runtime): a credential another process wrote — the interactive
    /// client's `/mcp` key flow stores through its own storage instance —
    /// becomes visible to the next view read, like the settings re-read
    /// above. The reload's failure surfaces to the caller: a malformed
    /// document or a lock that could not be acquired leaves the manager
    /// serving its previous credentials, and a successful reload must
    /// not be reported over that.
    ///
    /// # Errors
    ///
    /// Returns the storage reload's error when the document cannot be
    /// read or parsed (a malformed `auth.json`, an unacquirable lock):
    /// the manager keeps its previous credentials in that case.
    pub fn reload_auth_storage(&mut self) -> Result<(), String> {
        let storage = self.auth_storage.clone();
        let mut handle = storage.blocking_lock();
        handle.reload();
        match handle.load_error() {
            Some(error) => Err(error.to_string()),
            None => Ok(()),
        }
    }

    /// The resolved integrations (login resolution and status displays).
    pub(crate) fn integrations(&self) -> &HashMap<String, ResolvedIntegration> {
        &self.integrations
    }

    /// The shared auth store the login flow persists into.
    pub(crate) fn auth_storage_handle(&self) -> Arc<tokio::sync::Mutex<AuthStorage>> {
        Arc::clone(&self.auth_storage)
    }

    /// Remove a connection record by server id (used by CLI logout to stay in sync
    /// with `auth.json`).
    ///
    /// # Errors
    ///
    /// Returns an error when writing `mcp-connections.json` fails.
    ///
    /// # Panics
    ///
    /// Panics if the connection store mutex is poisoned.
    pub fn remove_connection_record(&self, server: &str) -> anyhow::Result<()> {
        self.connection_store.lock().unwrap().remove(server)
    }

    /// Wire (or clear) the interactive login behind the `mcp.begin_login`
    /// host request; hosts with a login UI set it before host handlers register.
    pub fn set_begin_login(&mut self, begin_login: Option<BeginLoginFn>) {
        self.begin_login = begin_login;
    }

    fn resolve_integrations(&mut self) {
        self.resolve_integrations_over_catalog();
    }

    /// Whether ACP server configs owned by `owner_id` may be released.
    ///
    /// # Panics
    ///
    /// Panics if the ACP owner mutex is poisoned.
    pub fn can_release_acp_servers(&self, owner_id: &str) -> bool {
        self.acp_owner_id
            .lock()
            .unwrap()
            .as_deref()
            .is_none_or(|owner| owner == owner_id)
    }

    /// Replace the ACP-supplied session servers, fenced by owner. `false`
    /// when nothing changed (or the owner does not own what is cleared).
    ///
    /// # Errors
    ///
    /// Returns an error when `owner_id` is empty, or two servers share a name.
    ///
    /// # Panics
    ///
    /// Panics if the ACP owner or ACP server mutexes are poisoned.
    pub fn replace_acp_servers(
        &self,
        servers: &[AcpMcpServerConfig],
        owner_id: &str,
    ) -> anyhow::Result<bool> {
        if owner_id.is_empty() {
            anyhow::bail!("ACP MCP owner id is required");
        }
        let owner_fence = self.acp_owner_id.lock().unwrap().clone();
        if servers.is_empty() && owner_fence.as_deref() != Some(owner_id) {
            return Ok(false);
        }
        if !servers.is_empty()
            && owner_fence
                .as_deref()
                .is_some_and(|owner| owner != owner_id)
        {
            anyhow::bail!("ACP MCP configuration is owned by another client");
        }
        let mut next: HashMap<String, AcpMcpServerConfig> = HashMap::new();
        for server in servers {
            if next.contains_key(server.name()) {
                anyhow::bail!("Duplicate ACP MCP server: {}", server.name());
            }
            next.insert(server.name().to_string(), server.clone());
        }
        let mut acp_servers = self.acp_servers.lock().unwrap();
        let unchanged = next.len() == acp_servers.len()
            && next.iter().all(|(name, config)| {
                acp_servers.get(name).is_some_and(|current| {
                    serde_json::to_value(current).ok() == serde_json::to_value(config).ok()
                })
            });
        if unchanged {
            return Ok(false);
        }
        *acp_servers = next;
        *self.acp_owner_id.lock().unwrap() = (!servers.is_empty()).then(|| owner_id.to_string());
        Ok(true)
    }

    /// True when valid credentials exist for the integration (drives enablement).
    fn is_authed(&self, integration: &ResolvedIntegration) -> bool {
        if integration.blocked_reason.is_some() {
            return false;
        }
        if !integration.config.is_enabled() {
            return false;
        }
        // A bundled catalog service owns its name; a shadowing user entry is dead by design.
        if integration.user_declared && self.is_reserved_server_name(&integration.server) {
            return false;
        }
        if matches!(integration.config, McpServerConfig::Stdio { .. }) {
            return true;
        }
        let McpServerConfig::Http {
            url,
            bearer_token_env_var,
            ..
        } = &integration.config
        else {
            unreachable!("stdio handled above");
        };
        let all = self.auth_storage_blocking_snapshot();
        let credential = all
            .get(&provider_id(&integration.server))
            .and_then(|value| {
                serde_json::from_value::<crate::auth::types::AuthCredential>(value.clone()).ok()
            });
        if !integration.user_declared && !integration.uses_oauth {
            // Catalog entry without OAuth: credential-free dispatch ONLY for an explicitly public
            // no-auth, setup-ready descriptor; a token service. Everything else fails closed.
            if integration.credential_free_eligible {
                return true;
            }
            if integration.static_token_eligible {
                return super::catalog_views::mcp_static_token_usable(credential.as_ref(), url)
                    .is_ok();
            }
            return false;
        }
        if let Some(env_var) = bearer_token_env_var {
            // The configured env var is the ONLY credential source: when it is unset, a stale OAuth
            // credential must never authorize dispatch.
            return std::env::var(env_var).is_ok_and(|value| !value.trim().is_empty());
        }
        // ONE shared grant-usability rule (with the view states): typed
        // oauth, non-empty access, endpoint binding, no expired-no-refresh.
        super::catalog_views::oauth_grant_usable(credential.as_ref(), url).is_ok()
    }

    pub(super) fn auth_storage_blocking_snapshot(&self) -> serde_json::Map<String, Value> {
        // The auth storage data map, read without refresh side effects.
        let storage = self.auth_storage.clone();
        let handle = storage.blocking_lock();
        let all = handle.get_all();
        match serde_json::to_value(&all) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::default(),
        }
    }

    /// Auth gating the system prompt and resource loader need: `-<server>/SKILL.md` overrides for
    /// built-ins the user is not logged into, plus the enabled persistent generic servers.
    #[must_use]
    pub fn prompt_gating(
        user_servers: std::collections::HashMap<String, McpServerConfig>,
        agent_dir: &std::path::Path,
    ) -> (Vec<String>, Vec<String>, McpManager) {
        let user_servers: UserServersFn = Arc::new(move || Some(user_servers.clone()));
        let oauth_user_servers = Arc::clone(&user_servers);
        let manager = McpManager::new(McpManagerOptions {
            auth_storage: crate::auth::AuthStorage::create_with_oauth(
                agent_dir,
                std::sync::Arc::new(McpOAuth::new(oauth_user_servers)),
            ),
            get_user_servers: Box::new(move || user_servers()),
            begin_login: None,
            agent_dir: Some(agent_dir.to_path_buf()),
            get_catalog_sources: None,
            remote_source: None,
            probe_override: None,
        });
        (
            manager.get_disabled_builtin_skill_overrides(),
            manager.get_enabled_persistent_generic_servers(),
            manager,
        )
    }

    /// `-<server>/SKILL.md` overrides for every built-in integration the user
    /// is not logged into.
    pub fn get_disabled_builtin_skill_overrides(&self) -> Vec<String> {
        BUILTIN_MCP_CATALOG
            .iter()
            .filter_map(|(server, _, _)| {
                let integration = self.integrations.get(*server)?;
                (!self.is_authed(integration)).then(|| format!("-{server}/SKILL.md"))
            })
            .collect()
    }

    /// Session-scoped servers supplied by the active ACP client.
    ///
    /// # Panics
    ///
    /// Panics if the ACP server mutex is poisoned.
    pub fn get_acp_servers(&self) -> Vec<AcpMcpServerConfig> {
        self.acp_servers.lock().unwrap().values().cloned().collect()
    }

    /// Enabled servers available through the generic kernel API: user- declared plus connected
    /// catalog services.
    pub fn get_enabled_persistent_generic_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .integrations
            .values()
            .filter(|integration| {
                // Ownership/id checks first: `is_authed` reads the auth
                // store and must not run for filtered-out integrations.
                is_generic_server_name(&integration.server)
                    && if integration.user_declared {
                        get_catalog_entry(&integration.server).is_none()
                    } else {
                        // Catalog services: connected and not legacy
                        // builtins (their ids resolve through skills).
                        integration.catalog_service_id.is_some()
                            && self
                                .service_descriptor(&integration.server)
                                .is_some_and(|service| !service.legacy_builtin)
                    }
                    && self.is_authed(integration)
            })
            .map(|integration| integration.server.clone())
            .collect();
        servers.sort();
        servers
    }

    /// The connections roster for the `/mcp` connections view. Sorted by label.
    pub fn connection_roster(&self) -> Vec<McpConnectionEntry> {
        let generic: std::collections::HashSet<String> = self
            .get_enabled_persistent_generic_servers()
            .into_iter()
            .collect();
        let mut entries: Vec<McpConnectionEntry> = self
            .integrations
            .values()
            .map(|integration| {
                let transport = integration.config.server_type().to_string();
                let auth_kind = if integration.uses_oauth {
                    "subscription"
                } else if matches!(
                    &integration.config,
                    McpServerConfig::Http {
                        bearer_token_env_var: Some(_),
                        ..
                    }
                ) {
                    "api key"
                } else {
                    transport.as_str()
                };
                McpConnectionEntry {
                    server: integration.server.clone(),
                    label: integration.label.clone(),
                    connected: self.is_authed(integration),
                    uses_oauth: integration.uses_oauth,
                    auth_kind: auth_kind.to_string(),
                    transport,
                    user_declared: integration.user_declared,
                    generic: generic.contains(&integration.server),
                }
            })
            .collect();
        entries.sort_by_key(|entry| entry.label.to_lowercase());
        entries
    }

    /// Status for the `/mcp list` command.
    pub fn list_status(&self) -> Vec<McpServerStatus> {
        self.integrations
            .values()
            .map(|integration| McpServerStatus {
                server: integration.server.clone(),
                label: integration.label.clone(),
                enabled: self.is_authed(integration),
                uses_oauth: integration.uses_oauth,
            })
            .collect()
    }
}
