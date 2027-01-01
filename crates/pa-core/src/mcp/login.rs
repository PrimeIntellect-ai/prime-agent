//! Login execution for MCP integrations: resolve a server's OAuth setup, run
//! the interactive flow, persist the endpoint-bound credential, and wire the
//! `mcp.begin_login` host request in product paths.

use std::sync::{Arc, Mutex, Weak};

use anyhow::{anyhow, Context as _, Result};

use crate::auth::types::AuthCredential;
use crate::auth::{AuthStorage, OAuthIntegration};

use super::oauth::{mcp_login, McpLoginUi, McpOAuthConfig};
use super::oauth_http::OAuthHttp;
use super::{McpManager, McpServerConfig, UserServersFn};

/// One server's login execution: the resolved OAuth config plus the auth store. Detached from the
/// manager on purpose — the flow awaits UI input, so no manager lock may be held across it.
pub struct McpLoginContext {
    server: String,
    config: McpOAuthConfig,
    auth_storage: Arc<tokio::sync::Mutex<AuthStorage>>,
}

impl McpLoginContext {
    /// Run the flow and persist the credential under `mcp:<server>`.
    ///
    /// # Errors
    ///
    /// Returns an error when the OAuth login flow fails or saving the
    /// credential fails.
    pub async fn run(self, ui: &dyn McpLoginUi, http: &dyn OAuthHttp) -> Result<AuthCredential> {
        let provider_id = format!("mcp:{}", self.server);
        let credential = mcp_login(http, &self.config, ui).await?;
        let mut auth = self.auth_storage.lock().await;
        if auth.load_error().is_some() {
            return Err(anyhow!("auth storage failed to load; login was not saved"));
        }
        auth.set(&provider_id, credential.clone());
        if let Some(error) = auth.drain_errors().pop() {
            return Err(anyhow!(error)).context("could not save login credentials");
        }
        Ok(credential)
    }
}

impl McpManager {
    /// The server's OAuth config when the integration exists and uses
    /// OAuth (builtin catalog entries and `--oauth` user servers).
    pub fn oauth_config(&self, server: &str) -> Option<McpOAuthConfig> {
        let integration = self.integrations().get(server)?;
        if !integration.uses_oauth {
            return None;
        }
        let McpServerConfig::Http {
            url,
            client_id,
            callback_port,
            client_secret,
            scopes,
            ..
        } = &integration.config
        else {
            unreachable!("uses_oauth implies an http config");
        };
        // Slack defaults follow the endpoint; explicit user settings take precedence.
        let slack = url == "https://mcp.slack.com/mcp";
        Some(McpOAuthConfig {
            server: integration.server.clone(),
            label: integration.label.clone(),
            url: url.clone(),
            client_id: client_id
                .clone()
                .or_else(|| slack.then(|| "1601185624273.8899143856786".to_string())),
            callback_port: (*callback_port).or(slack.then_some(3118)),
            client_secret: client_secret.clone(),
            scopes: scopes.clone(),
        })
    }

    /// The execution context for one login: resolve the config, detach the auth
    /// store handle. Unknown and non-OAuth servers error with the TS wording.
    ///
    /// # Errors
    ///
    /// Returns an error when the server is not a known MCP integration or does
    /// not use OAuth.
    pub fn login_context(&self, server: &str) -> Result<McpLoginContext> {
        let Some(config) = self.oauth_config(server) else {
            return Err(anyhow!("Unknown MCP integration: {server}"));
        };
        Ok(McpLoginContext {
            server: server.to_string(),
            config,
            auth_storage: self.auth_storage_handle(),
        })
    }
}

/// Wire a login UI into the manager so its `mcp.begin_login` host request runs the full flow. The
/// wire is weak on the manager: a dropped manager fails the request instead of keeping the store
/// alive.
///
/// # Panics
///
/// The wired login panics if the MCP manager mutex is poisoned.
pub fn wire_begin_login(
    manager: &Arc<Mutex<McpManager>>,
    ui: Arc<dyn McpLoginUi>,
    http: Arc<dyn OAuthHttp>,
) {
    let weak: Weak<Mutex<McpManager>> = Arc::downgrade(manager);
    let begin_login = move |server: String| {
        let weak = Weak::clone(&weak);
        let ui = Arc::clone(&ui);
        let http = Arc::clone(&http);
        let login = async move {
            let manager = weak
                .upgrade()
                .ok_or_else(|| anyhow!("the MCP manager is no longer running"))?;
            let context = {
                let manager = manager.lock().expect("MCP manager lock poisoned");
                manager.login_context(&server)
            };
            context?.run(ui.as_ref(), http.as_ref()).await?;
            Ok(())
        };
        // The seam hands out a boxed future; the host handler pins it
        // once it takes ownership.
        let boxed: super::BeginLoginFuture = Box::new(login);
        boxed
    };
    let mut manager = manager.lock().expect("MCP manager lock poisoned");
    manager.set_begin_login(Some(Arc::new(begin_login)));
}

/// The OAuth refresh implementation for `mcp:<server>` credentials: the `AuthStorage` expiry path
/// asks the stored endpoint for a fresh token.
pub struct McpOAuth {
    http: Arc<dyn OAuthHttp>,
    /// Reads `mcpServers`: a configured `clientSecret` stays in settings, never in the credential.
    user_servers: UserServersFn,
}

impl McpOAuth {
    #[must_use]
    pub fn new(user_servers: UserServersFn) -> Self {
        Self::with_http(Arc::new(super::ReqwestOAuthHttp::new()), user_servers)
    }

    /// A fixed transport (tests and embedded hosts).
    pub fn with_http(http: Arc<dyn OAuthHttp>, user_servers: UserServersFn) -> Self {
        McpOAuth { http, user_servers }
    }
}

impl McpOAuth {
    /// Refresh one provider's credential off the async runtime (the
    /// `AuthStorage` seam is synchronous by contract).
    fn refresh_blocking(
        &self,
        provider_id: &str,
        credentials: &AuthCredential,
    ) -> Result<AuthCredential, String> {
        let server = provider_id
            .strip_prefix("mcp:")
            .ok_or_else(|| format!("{provider_id} is not an MCP connection"))?
            .to_string();
        let AuthCredential::Oauth {
            endpoint: Some(endpoint),
            ..
        } = credentials
        else {
            return Err(format!(
                "the stored {provider_id} credential is not an endpoint-bound OAuth grant"
            ));
        };
        // Only the server entry the credential was issued for may lend its secret.
        let client_secret = (self.user_servers)()
            .and_then(|mut servers| servers.remove(&server))
            .and_then(|config| match config {
                McpServerConfig::Http {
                    url, client_secret, ..
                } if url == *endpoint => client_secret,
                McpServerConfig::Http { .. } | McpServerConfig::Stdio { .. } => None,
            });
        let config = McpOAuthConfig {
            server: server.clone(),
            label: server,
            url: endpoint.clone(),
            client_id: None,
            callback_port: None,
            client_secret,
            scopes: None,
        };
        let http = Arc::clone(&self.http);
        let credential = credentials.clone();
        // The caller may sit on any thread (a runtime worker, a blocking pool, or no runtime at
        // all), so the refresh runs on its own short-lived thread with a private runtime.
        std::thread::Builder::new()
            .name("mcp-oauth-refresh".to_string())
            .spawn(move || -> Result<AuthCredential, String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime
                    .block_on(super::oauth::mcp_refresh_token(
                        http.as_ref(),
                        &config,
                        &credential,
                    ))
                    .map_err(|error| format!("{error:#}"))
            })
            .map_err(|error| error.to_string())?
            .join()
            .map_err(|_| "the MCP token refresh thread panicked".to_string())?
    }
}

impl OAuthIntegration for McpOAuth {
    fn api_key_for(&self, _provider: &str, credential: &AuthCredential) -> Option<String> {
        match credential {
            AuthCredential::Oauth { access, .. } => Some(access.clone()),
            AuthCredential::ApiKey { .. } | AuthCredential::McpStaticToken { .. } => None,
        }
    }

    fn refresh(
        &self,
        provider_id: &str,
        credentials: &crate::auth::AuthStorageData,
    ) -> Result<AuthCredential, String> {
        let credential = credentials
            .credential(provider_id)
            .ok_or_else(|| "no stored credential".to_string())?;
        self.refresh_blocking(provider_id, &credential)
    }
}

#[cfg(test)]
mod tests;
