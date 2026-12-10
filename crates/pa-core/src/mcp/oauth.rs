//! The interactive MCP OAuth login flow and its refresh path.
//!
//! One login: discover the server's OAuth metadata, register (or take) a
//! client, run the PKCE flow against a local callback server while racing a
//! manual paste, and hand back endpoint-bound credentials.

use std::future::Future;
use std::pin::Pin;

use anyhow::{anyhow, bail, Result};
use tokio::time::Duration;

use crate::auth::types::AuthCredential;

use super::oauth_callback::{CallbackCode, CallbackServer};
use super::oauth_discovery::{
    canonical_resource, discover, exchange_token, generate_pkce, parse_redirect_input,
    random_state, register_client, validated_https_url, AudienceMode, TokenResponse,
    TOKEN_EXPIRY_BUFFER_MS,
};
use super::oauth_http::OAuthHttp;
use url::Url;

/// One MCP server's OAuth setup: builtin catalog entries and `--oauth`
/// user servers both reduce to this.
#[derive(Debug, Clone, PartialEq)]
pub struct McpOAuthConfig {
    /// MCP server name; the credential lands under `mcp:<server>`.
    pub server: String,
    /// Human-readable label for progress and error messages.
    pub label: String,
    /// The MCP resource URL discovery starts from.
    pub url: String,
    /// Pre-registered client id (servers without dynamic registration).
    pub client_id: Option<String>,
    /// Fixed loopback port registered for a public client; otherwise use the DCR port range.
    pub callback_port: Option<u16>,
    /// Secret of a pre-registered confidential client, sent as `client_secret_post`.
    pub client_secret: Option<String>,
    /// Requested scopes; defaults to the server's advertised scopes.
    pub scopes: Option<String>,
}

/// The interactive surface a login drives (the TS `OAuthLoginCallbacks`).
pub trait McpLoginUi: Send + Sync {
    /// Narration for slow steps (discovery, registration, exchange).
    fn on_progress(&self, message: &str);
    /// The authorization URL to open in a browser, plus instructions.
    fn on_auth(&self, url: &str, instructions: &str);
    /// Ask the user for one line of input (the callback fallback when no
    /// manual-paste surface exists). An error means the login was cancelled.
    fn on_prompt(
        &self,
        message: &str,
        placeholder: &str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>>;
    /// The manual-paste channel racing the browser callback: `None` when
    /// the surface offers none. Resolving `None` cancels the paste.
    fn on_manual_code_input(&self) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>>;
}

/// Wall-clock milliseconds since the epoch (the `expires` convention).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MAX, |elapsed| elapsed.as_millis() as i64)
}

/// The audience binding a login persists with the credential (the TS
/// `Discovery` trio): the declared resource, the PRM-selected issuer, and
/// how the resource associates with the configured endpoint.
#[derive(Debug, Clone, Default)]
struct ResourceBinding {
    resource: Option<String>,
    issuer: Option<String>,
    audience_mode: Option<String>,
}

/// Build the credential the flow persists. A missing `expires_in` defaults to one hour; some
/// servers omit `refresh_token`, so the prior one is kept.
fn to_credentials(
    token: TokenResponse,
    token_endpoint: &str,
    client_id: &str,
    endpoint: Option<&str>,
    binding: &ResourceBinding,
    previous_refresh: Option<&str>,
) -> AuthCredential {
    let lifetime_ms = token
        .expires_in
        .map_or(3600 * 1000, |seconds| seconds.saturating_mul(1000));
    let buffer_ms = if lifetime_ms <= 0 {
        0
    } else {
        TOKEN_EXPIRY_BUFFER_MS.min(lifetime_ms / 4)
    };
    AuthCredential::Oauth {
        access: token.access_token,
        refresh: token
            .refresh_token
            .filter(|token| !token.is_empty())
            .or_else(|| {
                previous_refresh
                    .filter(|token| !token.is_empty())
                    .map(str::to_string)
            }),
        expires: now_ms().saturating_add(lifetime_ms - buffer_ms),
        account_id: None,
        endpoint: endpoint.map(str::to_string),
        token_endpoint: Some(token_endpoint.to_string()),
        client_id: (!client_id.is_empty()).then(|| client_id.to_string()),
        resource: binding.resource.clone(),
        issuer: binding.issuer.clone(),
        audience_mode: binding.audience_mode.clone(),
        enterprise_url: None,
    }
}

/// The authorization URL a login opens: the PKCE challenge, the CSRF state,
/// the callback redirect, the scopes, and the resource indicator.
fn authorization_url(endpoint: &str, params: &[(String, String)]) -> Result<String> {
    let mut url = Url::parse(endpoint).map_err(|_| anyhow!("Authorization endpoint is invalid"))?;
    for (name, value) in params {
        url.query_pairs_mut().append_pair(name, value);
    }
    Ok(url.to_string())
}

/// What one manual paste settled into.
enum ManualOutcome {
    /// A valid pasted redirect.
    Code(CallbackCode),
    /// The paste surface cancelled without usable input.
    Cancelled,
    /// A real paste failed validation (bad state, no code).
    Failed(anyhow::Error),
}

/// Run one interactive login; the returned credential is ready to persist under `mcp:<server>`.
///
/// # Errors
///
/// Returns an error when discovery, registration, the callback server, the
/// paste validation, or the token exchange fails.
pub async fn mcp_login(
    http: &dyn OAuthHttp,
    config: &McpOAuthConfig,
    ui: &dyn McpLoginUi,
) -> Result<AuthCredential> {
    super::oauth_callback::validate_callback_port(config.callback_port)?;
    let discovery = discover(http, &config.url).await?;
    ui.on_progress(&format!(
        "Discovered {}",
        discovery
            .issuer
            .as_deref()
            .unwrap_or(discovery.metadata.issuer.as_str())
    ));

    // SEP-835: configured scopes, then the protected-resource metadata's
    // scopes; never a blind AS-wide join.
    let scope = config
        .scopes
        .clone()
        .or_else(|| {
            discovery
                .protected_resource
                .as_ref()
                .and_then(|protected| protected.scopes_supported.as_ref())
                .map(|scopes| scopes.join(" "))
        })
        .unwrap_or_default();

    let client_id = if let Some(client_id) = &config.client_id {
        client_id.clone()
    } else {
        let Some(registration_endpoint) = &discovery.metadata.registration_endpoint else {
            bail!(
                "{} does not support dynamic client registration and no clientId was \
                     configured. Set a pre-registered client id for this server.",
                config.label
            );
        };
        ui.on_progress("Registering OAuth client…");
        register_client(
            http,
            registration_endpoint,
            &config.label,
            (!scope.is_empty()).then_some(scope.as_str()),
            config.callback_port,
        )
        .await?
    };

    let (verifier, challenge) = generate_pkce();
    // `state` is independent of the PKCE verifier: the verifier is the
    // token-exchange secret, `state` is echoed on the redirect URL.
    let state = random_state();
    let callback = CallbackServer::start(&config.label, config.callback_port, &state).await?;
    let redirect_uri = callback.redirect_uri();
    let mut auth_params: Vec<(String, String)> = vec![
        ("client_id".to_string(), client_id.clone()),
        ("response_type".to_string(), "code".to_string()),
        ("redirect_uri".to_string(), redirect_uri.clone()),
        ("code_challenge".to_string(), challenge),
        ("code_challenge_method".to_string(), "S256".to_string()),
        ("state".to_string(), state.clone()),
    ];
    if !scope.is_empty() {
        auth_params.push(("scope".to_string(), scope));
    }
    if let Some(resource) = &discovery.resource {
        auth_params.push(("resource".to_string(), resource.clone()));
    }
    // Google issues a refresh token only for offline access, and re-issues one only on consent.
    if discovery.metadata.issuer == "https://accounts.google.com" {
        auth_params.push(("access_type".to_string(), "offline".to_string()));
        auth_params.push(("prompt".to_string(), "consent".to_string()));
    }
    let auth_url = authorization_url(&discovery.metadata.authorization_endpoint, &auth_params)?;
    ui.on_auth(
        &auth_url,
        "Complete login in your browser. If the browser is on another machine, paste the \
         final redirect URL here.",
    );

    // Race the local callback server against a manual paste. A real paste cancels the callback
    // waiter; manual cancellation settles it after a short grace so an in-flight browser redirect
    // can win first.
    let mut manual_input = ui.on_manual_code_input().map(|manual| {
        // Keep this future inside the login: a detached task could retain the callback
        // server after the user cancelled the parent login.
        let callback = &callback;
        let state = state.clone();
        Box::pin(async move {
            let Some(input) = manual.await else {
                tokio::time::sleep(Duration::from_millis(500)).await;
                callback.cancel().await;
                return ManualOutcome::Cancelled;
            };
            match parse_redirect_input(&input, &state) {
                Ok((code, state)) => {
                    callback.cancel().await;
                    ManualOutcome::Code(CallbackCode { code, state })
                }
                Err(error) => {
                    // A validation error on a real paste is a genuine failure the caller surfaces;
                    // a cancelled surface is not.
                    let genuine = error.to_string().contains("state mismatch")
                        || error.to_string().contains("authorization code");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    callback.cancel().await;
                    if genuine {
                        ManualOutcome::Failed(error)
                    } else {
                        ManualOutcome::Cancelled
                    }
                }
            }
        })
    });

    let (mut result, manual_outcome) = if let Some(input) = manual_input.as_mut() {
        callback.wait_for_code_or_input(input.as_mut()).await
    } else {
        (callback.wait_for_code().await, None)
    };
    let mut manual_error: Option<anyhow::Error> = None;
    if result.is_none() {
        if let Some(input) = manual_input.take() {
            let outcome = match manual_outcome {
                Some(outcome) => outcome,
                None => input.await,
            };
            match outcome {
                ManualOutcome::Code(code) => result = Some(code),
                ManualOutcome::Cancelled => {}
                ManualOutcome::Failed(error) => manual_error = Some(error),
            }
        } else {
            // No paste surface: a blocking prompt is the fallback once the
            // callback has settled without a redirect.
            let input = ui
                .on_prompt(
                    "Paste the authorization code or full redirect URL:",
                    &redirect_uri,
                )
                .await?;
            let (code, state) = parse_redirect_input(&input, &state)?;
            result = Some(CallbackCode { code, state });
        }
    }
    drop(manual_input);
    callback.cancel().await;
    let Some(result) = result else {
        return Err(manual_error.unwrap_or_else(|| anyhow!("Missing authorization code")));
    };
    if result.state != state {
        bail!("OAuth state mismatch");
    }

    ui.on_progress("Exchanging authorization code for tokens…");
    let mut token_params: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), result.code),
        ("redirect_uri".to_string(), redirect_uri),
        ("client_id".to_string(), client_id.clone()),
        ("code_verifier".to_string(), verifier),
    ];
    if let Some(client_secret) = &config.client_secret {
        token_params.push(("client_secret".to_string(), client_secret.clone()));
    }
    if let Some(resource) = &discovery.resource {
        token_params.push(("resource".to_string(), resource.clone()));
    }
    let token = exchange_token(http, &discovery.metadata.token_endpoint, &token_params).await?;
    Ok(to_credentials(
        token,
        &discovery.metadata.token_endpoint,
        &client_id,
        Some(&config.url),
        &ResourceBinding {
            resource: discovery.resource.clone(),
            issuer: discovery.issuer.clone(),
            audience_mode: discovery
                .audience_mode
                .map(AudienceMode::as_str)
                .map(str::to_string),
        },
        None,
    ))
}

/// Refresh stored credentials. Every binding the login established must
/// still hold; anything drifted requires a fresh login.
///
/// # Errors
///
/// Returns an error when the stored credential is not OAuth, is no longer
/// bound to the same endpoint, resource audience (exact grants pin to the
/// canonical endpoint, origin-mode grants to the endpoint's origin),
/// issuer, or token endpoint, carries an unknown audience mode, no refresh
/// token, when discovery fails or changed modes, or when the token exchange
/// fails.
///
/// # Panics
///
/// The `expect` on the discovery resource is unreachable.
pub async fn mcp_refresh_token(
    http: &dyn OAuthHttp,
    config: &McpOAuthConfig,
    credentials: &AuthCredential,
) -> Result<AuthCredential> {
    let AuthCredential::Oauth {
        refresh,
        endpoint,
        token_endpoint,
        client_id,
        resource,
        issuer,
        audience_mode,
        ..
    } = credentials
    else {
        bail!(
            "Stored credentials for {} are not OAuth; re-run /mcp and select {}",
            config.label,
            config.server
        );
    };
    if endpoint.as_deref() != Some(config.url.as_str()) {
        bail!(
            "Stored OAuth credentials are not bound to {}; re-run /mcp and select {}",
            config.url,
            config.server
        );
    }
    let endpoint_url = validated_https_url(&config.url, "MCP endpoint")?;
    let configured_resource = canonical_resource(&endpoint_url);
    if let Some(stored_resource) = resource {
        // Audience-aware binding (TS parity): exact grants (and legacy
        // grants, which were only ever issued under exact matching) pin to
        // the canonical endpoint; origin-mode grants pin to the endpoint's
        // exact origin. Anything else fails closed.
        let stored_audience = canonical_resource(&validated_https_url(
            stored_resource,
            "Stored resource audience",
        )?);
        let allowed_audience = if audience_mode.as_deref() == Some("origin") {
            endpoint_url.origin().ascii_serialization()
        } else {
            configured_resource.clone()
        };
        if stored_audience != allowed_audience {
            bail!(
                "Stored OAuth credentials are not bound to {allowed_audience}; re-run /mcp \
                 and select {}",
                config.server
            );
        }
    }
    match (resource.is_some(), issuer.is_some()) {
        (true, true) | (false, false) => {}
        _ => bail!(
            "Stored OAuth credentials for {} have incomplete resource binding; re-run /mcp \
             and select {}",
            config.label,
            config.server
        ),
    }
    // Stored audience modes are JSON-sourced; unknown values require
    // re-login.
    if resource.is_some()
        && audience_mode.is_some()
        && audience_mode.as_deref() != Some("exact")
        && audience_mode.as_deref() != Some("origin")
    {
        bail!(
            "Stored OAuth credentials for {} have an unknown audience mode; re-run /mcp \
             and select {}",
            config.label,
            config.server
        );
    }
    // Legacy credentials predate audience modes: they were only ever
    // issued under exact resource matching, so only "exact" re-discovery
    // may serve them.
    let legacy_audience = resource.is_some() && audience_mode.is_none();
    if let Some(issuer) = issuer {
        validated_https_url(issuer, "Stored authorization server issuer")?;
    }
    let Some(refresh_token) = refresh.as_deref().filter(|token| !token.is_empty()) else {
        bail!(
            "No refresh token stored for {}; re-run /mcp and select {}",
            config.label,
            config.server
        );
    };

    let discovery = discover(http, &config.url).await?;
    if resource.is_some() != discovery.resource.is_some() {
        bail!(
            "OAuth discovery mode changed for {}; re-run /mcp and select {}",
            config.url,
            config.server
        );
    }
    if let Some(stored_resource) = resource {
        let current_resource = discovery
            .resource
            .as_deref()
            .expect("mode change rejected above");
        if stored_resource != current_resource || issuer.as_deref() != discovery.issuer.as_deref() {
            bail!(
                "Stored OAuth credentials do not match current protected-resource metadata \
                 for {}",
                config.url
            );
        }
        let current_mode = discovery.audience_mode;
        if legacy_audience && current_mode != Some(AudienceMode::Exact) {
            bail!(
                "Stored OAuth credentials for {} predate origin-level resource audiences and \
                 may not be refreshed against them; re-run /mcp and select {}",
                config.label,
                config.server
            );
        }
        if !legacy_audience && current_mode.map(AudienceMode::as_str) != audience_mode.as_deref() {
            bail!(
                "Stored OAuth credentials do not match current resource audience for {}; \
                 re-run /mcp and select {}",
                config.url,
                config.server
            );
        }
    }
    let stored_token_endpoint = token_endpoint.clone();
    let token_endpoint = stored_token_endpoint
        .clone()
        .unwrap_or_else(|| discovery.metadata.token_endpoint.clone());
    if let Some(stored_endpoint) = stored_token_endpoint {
        if stored_endpoint != discovery.metadata.token_endpoint {
            bail!(
                "Stored OAuth token endpoint does not match current authorization-server \
                 metadata for {}",
                config.url
            );
        }
    }
    let client_id = client_id
        .clone()
        .or_else(|| config.client_id.clone())
        .unwrap_or_default();
    if token_endpoint.is_empty() {
        bail!(
            "No token endpoint stored for {}; re-run /mcp and select {}",
            config.label,
            config.server
        );
    }
    let mut refresh_params: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh_token.to_string()),
    ];
    if !client_id.is_empty() {
        refresh_params.push(("client_id".to_string(), client_id.clone()));
    }
    if let Some(client_secret) = &config.client_secret {
        refresh_params.push(("client_secret".to_string(), client_secret.clone()));
    }
    if let Some(resource) = resource {
        refresh_params.push(("resource".to_string(), resource.clone()));
    }
    let token = exchange_token(http, &token_endpoint, &refresh_params).await?;
    Ok(to_credentials(
        token,
        &token_endpoint,
        &client_id,
        endpoint.as_deref(),
        &ResourceBinding {
            resource: resource.clone(),
            issuer: issuer.clone(),
            audience_mode: audience_mode.clone(),
        },
        refresh.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::oauth_http::{OAuthHttpRequest, OAuthHttpResponse};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A scripted transport: url -> response. Unknown urls fail the
    /// request (the TS suite throws on unexpected fetches).
    struct ScriptedHttp {
        responses: HashMap<String, OAuthHttpResponse>,
        seen: Mutex<Vec<(String, Option<String>)>>,
    }

    impl ScriptedHttp {
        fn new(responses: Vec<(&str, u16, Option<&str>, &str)>) -> Self {
            let responses = responses
                .into_iter()
                .map(|(url, status, header, body)| {
                    let mut headers =
                        vec![("content-type".to_string(), "application/json".to_string())];
                    if let Some(header) = header {
                        headers.push(("www-authenticate".to_string(), header.to_string()));
                    }
                    (
                        url.to_string(),
                        OAuthHttpResponse {
                            status,
                            headers,
                            body: body.to_string(),
                        },
                    )
                })
                .collect();
            ScriptedHttp {
                responses,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl OAuthHttp for ScriptedHttp {
        fn request(
            &self,
            request: OAuthHttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<OAuthHttpResponse>> {
            Box::pin(async move {
                self.seen
                    .lock()
                    .unwrap()
                    .push((request.url.clone(), request.body.clone()));
                match self.responses.get(&request.url) {
                    Some(response) => Ok(response.clone()),
                    None => Err(anyhow!("unexpected request: {}", request.url)),
                }
            })
        }
    }

    fn json_response(body: &serde_json::Value) -> String {
        body.to_string()
    }

    /// A login UI with a manual-paste surface: the paste is derived from the authorization URL the
    /// way a user would, or a fixed input when set.
    struct TestUi {
        auth_url: Mutex<String>,
        manual: Mutex<Option<String>>,
        progress: Mutex<Vec<String>>,
    }

    impl TestUi {
        fn with_manual_input(input: &str) -> Self {
            TestUi {
                auth_url: Mutex::new(String::new()),
                manual: Mutex::new(Some(input.to_string())),
                progress: Mutex::new(Vec::new()),
            }
        }
        fn from_auth_url() -> Self {
            TestUi {
                auth_url: Mutex::new(String::new()),
                manual: Mutex::new(None),
                progress: Mutex::new(Vec::new()),
            }
        }
    }

    impl McpLoginUi for std::sync::Arc<TestUi> {
        fn on_progress(&self, message: &str) {
            self.progress.lock().unwrap().push(message.to_string());
        }
        fn on_auth(&self, url: &str, _instructions: &str) {
            *self.auth_url.lock().unwrap() = url.to_string();
        }
        fn on_prompt(
            &self,
            _message: &str,
            _placeholder: &str,
        ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>> {
            Box::pin(async { Err(anyhow!("prompt surface unavailable in tests")) })
        }
        fn on_manual_code_input(
            &self,
        ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>> {
            // The paste surface exists once a login is live (the surface
            // resolves from the authorization URL like a user would).
            let ui = std::sync::Arc::clone(self);
            Some(Box::pin(async move {
                if let Some(input) = ui.manual.lock().unwrap().take() {
                    return Some(input);
                }
                let auth_url = ui.auth_url.lock().unwrap().clone();
                let url = Url::parse(&auth_url).ok()?;
                let redirect = url
                    .query_pairs()
                    .find(|(key, _)| key == "redirect_uri")
                    .map(|(_, value)| value.to_string())?;
                let state = url
                    .query_pairs()
                    .find(|(key, _)| key == "state")
                    .map(|(_, value)| value.to_string())?;
                Some(format!("{redirect}?code=the-code&state={state}"))
            }))
        }
    }

    fn test_ui() -> std::sync::Arc<TestUi> {
        std::sync::Arc::new(TestUi::from_auth_url())
    }

    const RESOURCE: &str = "https://mcp.plane.so/http/mcp";
    const PLANE_ISSUER: &str = "https://mcp.plane.so/http";
    const PLANE_PRM_URL: &str =
        "https://mcp.plane.so/.well-known/oauth-protected-resource/http/mcp";
    const PLANE_META_URL: &str = "https://mcp.plane.so/.well-known/oauth-authorization-server/http";
    const PLANE_REGISTER: &str = "https://mcp.plane.so/http/register";
    const PLANE_TOKEN: &str = "https://mcp.plane.so/http/token";
    const PLANE_AUTHORIZE: &str = "https://mcp.plane.so/http/authorize";
    const ORIGIN_URL: &str = "https://srv.test/mcp";
    const ORIGIN_META_URL: &str = "https://srv.test/.well-known/oauth-authorization-server";
    const ORIGIN_AUTHORIZE: &str = "https://srv.test/authorize";
    const ORIGIN_REGISTER: &str = "https://srv.test/register";
    const ORIGIN_TOKEN: &str = "https://srv.test/token";

    fn plane_meta() -> serde_json::Value {
        serde_json::json!({
            "issuer": PLANE_ISSUER,
            "authorization_endpoint": PLANE_AUTHORIZE,
            "token_endpoint": PLANE_TOKEN,
            "registration_endpoint": PLANE_REGISTER,
            "scopes_supported": ["read", "write"],
        })
    }

    fn origin_meta() -> serde_json::Value {
        serde_json::json!({
            "issuer": "https://srv.test/tenant",
            "authorization_endpoint": ORIGIN_AUTHORIZE,
            "token_endpoint": ORIGIN_TOKEN,
            "registration_endpoint": ORIGIN_REGISTER,
            "scopes_supported": ["read", "write"],
        })
    }

    fn config(server: &str, url: &str) -> McpOAuthConfig {
        McpOAuthConfig {
            server: server.to_string(),
            label: server.to_string(),
            url: url.to_string(),
            client_id: None,
            callback_port: None,
            client_secret: None,
            scopes: None,
        }
    }

    #[tokio::test]
    async fn dropping_a_login_with_a_pending_paste_releases_the_registered_port() {
        struct PendingUi(Mutex<String>);
        impl McpLoginUi for PendingUi {
            fn on_progress(&self, _message: &str) {}
            fn on_auth(&self, url: &str, _instructions: &str) {
                *self.0.lock().unwrap() = url.to_string();
            }
            fn on_prompt(
                &self,
                _message: &str,
                _placeholder: &str,
            ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>> {
                Box::pin(std::future::pending())
            }
            fn on_manual_code_input(
                &self,
            ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>> {
                Some(Box::pin(std::future::pending()))
            }
        }
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
        ]);
        let reservation = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let mut config = config("Slack", ORIGIN_URL);
        config.client_id = Some("registered-client".to_string());
        config.callback_port = Some(port);
        let ui = PendingUi(Mutex::default());
        let mut login = Box::pin(mcp_login(&http, &config, &ui));
        assert!(futures::poll!(login.as_mut()).is_pending());
        assert!(
            !ui.0.lock().unwrap().is_empty(),
            "login reached browser authorization"
        );
        drop(login);
        let rebound = std::net::TcpListener::bind(("127.0.0.1", port))
            .expect("cancelling login must release its callback port before the next attempt");
        drop(rebound);
    }

    #[tokio::test(start_paused = true)]
    async fn settled_browser_code_wins_over_paste_cancel_and_validation_errors() {
        struct GraceUi {
            auth_url: Mutex<String>,
            input: Option<String>,
        }
        impl McpLoginUi for GraceUi {
            fn on_progress(&self, _message: &str) {}
            fn on_auth(&self, url: &str, _instructions: &str) {
                *self.auth_url.lock().unwrap() = url.to_string();
            }
            fn on_prompt(
                &self,
                _message: &str,
                _placeholder: &str,
            ) -> Pin<Box<dyn Future<Output = Result<String>> + Send>> {
                Box::pin(async { Err(anyhow!("unexpected fallback prompt")) })
            }
            fn on_manual_code_input(
                &self,
            ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send>>> {
                let input = self.input.clone();
                Some(Box::pin(async move { input }))
            }
        }
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_TOKEN,
                200,
                None,
                r#"{"access_token":"browser-access"}"#,
            ),
        ]);
        let client = pa_ai::utils::tls::http_client_builder().build().unwrap();
        for input in [
            None,
            Some("http://localhost/callback?code=paste&state=wrong".to_string()),
        ] {
            // Every schedule must succeed; repetition exercises select's fair branch ordering,
            // rather than retrying a failed login until it happens to succeed.
            for _ in 0..32 {
                let reservation = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let port = reservation.local_addr().unwrap().port();
                drop(reservation);
                let mut config = config("Slack", ORIGIN_URL);
                config.client_id = Some("registered-client".to_string());
                config.callback_port = Some(port);
                let ui = GraceUi {
                    auth_url: Mutex::default(),
                    input: input.clone(),
                };
                let mut login = Box::pin(mcp_login(&http, &config, &ui));
                assert!(futures::poll!(login.as_mut()).is_pending());
                let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
                let state = auth_url
                    .query_pairs()
                    .find(|(key, _)| key == "state")
                    .map(|(_, value)| value.into_owned())
                    .unwrap();
                let response = client
                    .get(format!(
                        "http://127.0.0.1:{port}/callback?code=browser-code&state={state}"
                    ))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::OK);
                // Both the browser result and the expired paste grace are now ready before
                // the login future is polled again; no wall-clock sleeps or timing guesses.
                tokio::time::advance(Duration::from_secs(1)).await;
                login
                    .await
                    .expect("the settled browser code must survive the paste outcome");
                let requests = http.seen.lock().unwrap();
                let (url, body) = requests.last().unwrap();
                assert_eq!(url, ORIGIN_TOKEN);
                assert!(body.as_ref().unwrap().contains("code=browser-code"));
            }
        }
    }

    /// The full Plane-style login through a manual paste: PRM, issuer
    /// metadata, DCR, and the token endpoint.
    #[tokio::test]
    async fn discovers_protected_resource_metadata_and_external_issuer() {
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 401, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [PLANE_ISSUER],
                    "scopes_supported": ["read", "write"],
                })),
            ),
            (PLANE_META_URL, 200, None, &json_response(&plane_meta())),
            (
                PLANE_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "plane-client" })),
            ),
            (
                PLANE_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "access-1",
                    "refresh_token": "refresh-1",
                    "expires_in": 3600,
                })),
            ),
        ]);
        let ui = test_ui();
        let credentials = mcp_login(&http, &config("plane", RESOURCE), &ui)
            .await
            .unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access,
                refresh,
                endpoint,
                token_endpoint,
                client_id,
                resource,
                issuer,
                audience_mode,
                ..
            } => {
                assert_eq!(access, "access-1");
                assert_eq!(refresh.as_deref(), Some("refresh-1"));
                assert_eq!(endpoint.as_deref(), Some(RESOURCE));
                assert_eq!(token_endpoint.as_deref(), Some(PLANE_TOKEN));
                assert_eq!(client_id.as_deref(), Some("plane-client"));
                assert_eq!(resource.as_deref(), Some(RESOURCE));
                assert_eq!(issuer.as_deref(), Some(PLANE_ISSUER));
                assert_eq!(audience_mode.as_deref(), Some("exact"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The registration request carried the resolved scope.
        let registration_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == PLANE_REGISTER)
            .cloned()
            .unwrap();
        let registration_body =
            serde_json::from_str::<serde_json::Value>(&registration_request.1.unwrap()).unwrap();
        assert_eq!(
            registration_body.get("scope").and_then(|v| v.as_str()),
            Some("read write")
        );
        // The authorization URL carries the client, the resource, and the
        // server's advertised scopes.
        let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
        let param = |name: &str| {
            auth_url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.to_string())
        };
        assert_eq!(param("client_id").as_deref(), Some("plane-client"));
        assert_eq!(param("resource").as_deref(), Some(RESOURCE));
        assert_eq!(param("scope").as_deref(), Some("read write"));
        assert_eq!(param("code_challenge_method").as_deref(), Some("S256"));
        // The token request carried the resource indicator.
        let token_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == PLANE_TOKEN)
            .cloned()
            .unwrap();
        let body = token_request.1.unwrap();
        assert!(body.contains("grant_type=authorization_code"));
        let encoded_resource = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("resource", RESOURCE)
            .finish();
        assert!(body.contains(&encoded_resource));
    }

    #[tokio::test]
    async fn origin_level_metadata_without_protected_resource() {
        let origin_prm = "https://srv.test/.well-known/oauth-protected-resource/mcp";
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (origin_prm, 404, None, ""),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "origin-client" })),
            ),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "origin-access",
                    "refresh_token": "origin-refresh",
                    "expires_in": 3600,
                })),
            ),
        ]);
        let ui = test_ui();
        let credentials = mcp_login(&http, &config("origin", ORIGIN_URL), &ui)
            .await
            .unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access,
                endpoint,
                resource,
                issuer,
                ..
            } => {
                assert_eq!(access, "origin-access");
                assert_eq!(endpoint.as_deref(), Some(ORIGIN_URL));
                assert_eq!(*resource, None);
                assert_eq!(*issuer, None);
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // No resource parameter on the authorization URL.
        let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
        assert!(!auth_url.query_pairs().any(|(key, _)| key == "resource"));
        // The root PRM location is never probed for a pathful resource.
        let urls: Vec<String> = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert!(
            !urls.contains(&"https://srv.test/.well-known/oauth-protected-resource".to_string())
        );
    }

    #[tokio::test]
    async fn www_authenticate_pointer_preferred() {
        let pointer = "https://metadata.example/resources/plane";
        let http = ScriptedHttp::new(vec![
            (
                RESOURCE,
                401,
                Some(
                    r#"Bearer realm="mcp", resource_metadata="https://metadata.example/resources/plane""#,
                ),
                "",
            ),
            (
                pointer,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [PLANE_ISSUER],
                })),
            ),
            (PLANE_META_URL, 200, None, &json_response(&plane_meta())),
            (
                PLANE_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "pointer-client" })),
            ),
            (
                PLANE_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "pointer-access" })),
            ),
        ]);
        let ui = test_ui();
        let credentials = mcp_login(&http, &config("plane", RESOURCE), &ui)
            .await
            .unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access,
                resource,
                issuer,
                ..
            } => {
                assert_eq!(access, "pointer-access");
                assert_eq!(resource.as_deref(), Some(RESOURCE));
                assert_eq!(issuer.as_deref(), Some(PLANE_ISSUER));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The derived PRM URL was never fetched.
        let urls: Vec<String> = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert!(!urls.contains(&PLANE_PRM_URL.to_string()));
    }

    #[tokio::test]
    async fn protected_resource_mismatch_fails() {
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 401, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": "https://attacker.example/mcp",
                    "authorization_servers": [PLANE_ISSUER],
                })),
            ),
        ]);
        let error = mcp_login(&http, &config("plane", RESOURCE), &test_ui())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("resource does not match the configured endpoint"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn prm_selected_issuer_must_match_exactly() {
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 401, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [PLANE_ISSUER],
                })),
            ),
            (
                PLANE_META_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "issuer": "https://wrong.example",
                    "authorization_endpoint": PLANE_AUTHORIZE,
                    "token_endpoint": PLANE_TOKEN,
                })),
            ),
            (
                "https://mcp.plane.so/http/.well-known/openid-configuration",
                404,
                None,
                "",
            ),
        ]);
        let error = mcp_login(&http, &config("plane", RESOURCE), &test_ui())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("issuer does not exactly match"), "{error}");
    }

    /// Pathful OIDC metadata when RFC 8414 serves a non-metadata document.
    #[tokio::test]
    async fn pathful_oidc_fallback() {
        let issuer = "https://login.example/tenant";
        let oidc_meta = "https://login.example/tenant/.well-known/openid-configuration";
        let oidc = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": "https://login.example/tenant/authorize",
            "token_endpoint": "https://login.example/tenant/token",
            "registration_endpoint": "https://login.example/tenant/register",
            "scopes_supported": ["read", "write"],
        });
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 404, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [issuer],
                })),
            ),
            (
                "https://login.example/.well-known/oauth-authorization-server/tenant",
                200,
                None,
                "<html>not metadata</html>",
            ),
            (oidc_meta, 200, None, &json_response(&oidc)),
            (
                "https://login.example/tenant/register",
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "c" })),
            ),
            (
                "https://login.example/tenant/token",
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "a", "expires_in": 60 })),
            ),
        ]);
        let credentials = mcp_login(&http, &config("plane", RESOURCE), &test_ui())
            .await
            .unwrap();
        match &credentials {
            AuthCredential::Oauth {
                resource, issuer, ..
            } => {
                assert_eq!(resource.as_deref(), Some(RESOURCE));
                assert_eq!(issuer.as_deref(), Some("https://login.example/tenant"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dynamic_registration_unavailable_fails_clearly() {
        let meta = serde_json::json!({
            "issuer": "https://srv.test/tenant",
            "authorization_endpoint": ORIGIN_AUTHORIZE,
            "token_endpoint": ORIGIN_TOKEN,
        });
        let origin_prm = "https://srv.test/.well-known/oauth-protected-resource/mcp";
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (origin_prm, 404, None, ""),
            (ORIGIN_META_URL, 200, None, &json_response(&meta)),
        ]);
        let error = mcp_login(&http, &config("slackish", ORIGIN_URL), &test_ui())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("dynamic client registration"), "{error}");
    }

    #[tokio::test]
    async fn redirected_token_post_rejected() {
        let credentials = AuthCredential::Oauth {
            access: "a".to_string(),
            refresh: Some("r".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some(ORIGIN_URL.to_string()),
            token_endpoint: Some(ORIGIN_TOKEN.to_string()),
            client_id: Some("c".to_string()),
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        };
        let origin_prm = "https://srv.test/.well-known/oauth-protected-resource/mcp";
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (origin_prm, 404, None, ""),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (ORIGIN_TOKEN, 302, None, "redirect"),
        ]);
        let error = mcp_refresh_token(&http, &config("origin", ORIGIN_URL), &credentials)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Token request to"), "{error}");
    }

    /// Refresh keeps the stored bindings, the resource indicator, and the
    /// prior refresh token when the server omits a new one.
    #[tokio::test]
    async fn refresh_validates_bindings() {
        let credentials = AuthCredential::Oauth {
            access: "access-1".to_string(),
            refresh: Some("old-refresh".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some(RESOURCE.to_string()),
            token_endpoint: Some(PLANE_TOKEN.to_string()),
            client_id: Some("client-xyz".to_string()),
            resource: Some(RESOURCE.to_string()),
            issuer: Some(PLANE_ISSUER.to_string()),
            audience_mode: None,
            enterprise_url: None,
        };
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 401, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [PLANE_ISSUER],
                })),
            ),
            (PLANE_META_URL, 200, None, &json_response(&plane_meta())),
            (
                PLANE_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "access-2",
                    "expires_in": 1800,
                })),
            ),
        ]);
        let refreshed = mcp_refresh_token(&http, &config("plane", RESOURCE), &credentials)
            .await
            .unwrap();
        match &refreshed {
            AuthCredential::Oauth {
                access,
                refresh,
                endpoint,
                resource,
                issuer,
                token_endpoint,
                ..
            } => {
                assert_eq!(access, "access-2");
                // Some servers omit refresh_token on refresh; the prior one
                // stays.
                assert_eq!(refresh.as_deref(), Some("old-refresh"));
                assert_eq!(endpoint.as_deref(), Some(RESOURCE));
                assert_eq!(resource.as_deref(), Some(RESOURCE));
                assert_eq!(issuer.as_deref(), Some(PLANE_ISSUER));
                assert_eq!(token_endpoint.as_deref(), Some(PLANE_TOKEN));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The refresh request carried the resource and the stored client.
        let token_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == PLANE_TOKEN)
            .cloned()
            .unwrap();
        let body = token_request.1.unwrap();
        assert!(body.contains("grant_type=refresh_token"));
        assert!(body.contains("refresh_token=old-refresh"));
        assert!(body.contains("client_id=client-xyz"));

        // A different endpoint requires a fresh login.
        let retargeted = AuthCredential::Oauth {
            access: "a".to_string(),
            refresh: Some("r".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some("https://other.test/mcp".to_string()),
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        };
        let error = mcp_refresh_token(&http, &config("plane", RESOURCE), &retargeted)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not bound"), "{error}");

        // A stored token endpoint that drifted from current metadata is
        // refused without ever being contacted.
        let drifted = AuthCredential::Oauth {
            access: "a".to_string(),
            refresh: Some("r".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some(RESOURCE.to_string()),
            token_endpoint: Some("https://attacker.example/token".to_string()),
            client_id: Some("client-xyz".to_string()),
            resource: Some(RESOURCE.to_string()),
            issuer: Some(PLANE_ISSUER.to_string()),
            audience_mode: None,
            enterprise_url: None,
        };
        let error = mcp_refresh_token(&http, &config("plane", RESOURCE), &drifted)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("token endpoint does not match"), "{error}");
        let urls: Vec<String> = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert!(!urls.contains(&"https://attacker.example/token".to_string()));
    }

    /// A discovery-mode change (origin-only credentials against a
    /// resource-bound server) requires a fresh login.
    #[tokio::test]
    async fn discovery_mode_change_requires_relogin() {
        let credentials = AuthCredential::Oauth {
            access: "origin-access".to_string(),
            refresh: Some("origin-refresh".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some(RESOURCE.to_string()),
            token_endpoint: Some(PLANE_TOKEN.to_string()),
            client_id: Some("origin-client".to_string()),
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        };
        let http = ScriptedHttp::new(vec![
            (RESOURCE, 401, None, ""),
            (
                PLANE_PRM_URL,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": RESOURCE,
                    "authorization_servers": [PLANE_ISSUER],
                })),
            ),
            (PLANE_META_URL, 200, None, &json_response(&plane_meta())),
        ]);
        let error = mcp_refresh_token(&http, &config("plane", RESOURCE), &credentials)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("discovery mode changed"), "{error}");
        let urls: Vec<String> = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert!(!urls.contains(&PLANE_TOKEN.to_string()));
    }

    /// A genuine paste validation error surfaces; a cancelled paste keeps the browser path alive,
    /// then reports a missing code.
    #[tokio::test]
    async fn manual_paste_state_mismatch_surfaces() {
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "c" })),
            ),
        ]);
        let ui = std::sync::Arc::new(TestUi::with_manual_input(
            "http://localhost:53700/callback?code=stolen&state=other",
        ));
        let error = mcp_login(&http, &config("origin", ORIGIN_URL), &ui)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("OAuth state mismatch"), "{error}");
    }

    #[tokio::test]
    async fn zero_callback_port_fails_before_any_oauth_request() {
        for client_id in [None, Some("fixture-client".to_string())] {
            let http = ScriptedHttp::new(vec![]);
            let ui = test_ui();
            let mut login_config = config("fixture", ORIGIN_URL);
            login_config.client_id = client_id;
            login_config.callback_port = Some(0);
            let error = mcp_login(&http, &login_config, &ui).await.unwrap_err();
            assert!(error.to_string().contains("callbackPort"));
            assert!(http.seen.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn pre_registered_client_skips_registration_and_pins_the_redirect() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "root-access" })),
            ),
        ]);
        let ui = test_ui();
        let mut login_config = config("root", ORIGIN_URL);
        login_config.client_id = Some("root-client".to_string());
        login_config.callback_port = Some(port);
        let credentials = mcp_login(&http, &login_config, &ui).await.unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access, client_id, ..
            } => {
                assert_eq!(access, "root-access");
                assert_eq!(client_id.as_deref(), Some("root-client"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        let urls: Vec<String> = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect();
        assert!(!urls.contains(&ORIGIN_REGISTER.to_string()));
        let redirect_uri = format!("http://localhost:{port}/callback");
        let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
        let redirect = auth_url
            .query_pairs()
            .find(|(key, _)| key == "redirect_uri")
            .map(|(_, value)| value.to_string())
            .unwrap();
        assert_eq!(redirect, redirect_uri);
        let token_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == ORIGIN_TOKEN)
            .cloned()
            .unwrap();
        let body = token_request.1.unwrap();
        let encoded_redirect = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("redirect_uri", &redirect_uri)
            .finish();
        assert!(body.contains(&encoded_redirect));
    }

    #[tokio::test]
    async fn dynamic_registration_advertises_the_pinned_redirect() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "range-client" })),
            ),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "range-access" })),
            ),
        ]);
        let ui = test_ui();
        let mut login_config = config("origin", ORIGIN_URL);
        login_config.callback_port = Some(port);
        let credentials = mcp_login(&http, &login_config, &ui).await.unwrap();
        match &credentials {
            AuthCredential::Oauth { access, .. } => assert_eq!(access, "range-access"),
            other => panic!("oauth credential expected, got {other:?}"),
        }
        let registration_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == ORIGIN_REGISTER)
            .cloned()
            .unwrap();
        let registration_body =
            serde_json::from_str::<serde_json::Value>(&registration_request.1.unwrap()).unwrap();
        assert_eq!(
            registration_body.get("redirect_uris"),
            Some(&serde_json::json!([format!(
                "http://localhost:{port}/callback"
            )]))
        );
    }

    /// The Vercel shape (TS parity): a root endpoint whose declared
    /// resource keeps the trailing slash is component-equal, never a
    /// string-equal, match — the declared resource is the stored and sent
    /// audience.
    #[tokio::test]
    async fn root_endpoint_trailing_slash_resource_audience() {
        const ROOT: &str = "https://root.example";
        const ROOT_PRM: &str = "https://root.example/.well-known/oauth-protected-resource";
        const ROOT_AS: &str = "https://root.example/.well-known/oauth-authorization-server";
        let http = ScriptedHttp::new(vec![
            (ROOT, 401, None, ""),
            (
                ROOT_PRM,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": "https://root.example/",
                    "authorization_servers": [ROOT],
                    "scopes_supported": ["openid"],
                })),
            ),
            (
                ROOT_AS,
                200,
                None,
                &json_response(&serde_json::json!({
                    "issuer": ROOT,
                    "authorization_endpoint": "https://root.example/authorize",
                    "token_endpoint": "https://root.example/token",
                    "scopes_supported": ["openid"],
                })),
            ),
            (
                "https://root.example/token",
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "root-access",
                    "refresh_token": "root-refresh",
                })),
            ),
        ]);
        let ui = test_ui();
        let mut login_config = config("root", ROOT);
        login_config.client_id = Some("root-client".to_string());
        let credentials = mcp_login(&http, &login_config, &ui).await.unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access,
                endpoint,
                resource,
                issuer,
                audience_mode,
                ..
            } => {
                assert_eq!(access, "root-access");
                assert_eq!(endpoint.as_deref(), Some(ROOT));
                assert_eq!(resource.as_deref(), Some("https://root.example/"));
                assert_eq!(issuer.as_deref(), Some(ROOT));
                assert_eq!(audience_mode.as_deref(), Some("exact"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The declared resource and the PRM-advertised scope went out on
        // the authorization URL.
        let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
        let param = |name: &str| {
            auth_url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.to_string())
        };
        assert_eq!(param("resource").as_deref(), Some("https://root.example/"));
        assert_eq!(param("scope").as_deref(), Some("openid"));
        // The token request carried the declared resource.
        let token_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == "https://root.example/token")
            .cloned()
            .unwrap();
        let body = token_request.1.unwrap();
        let encoded_resource = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("resource", "https://root.example/")
            .finish();
        assert!(body.contains(&encoded_resource));
    }

    /// The Notion/Slack shape (TS parity): an origin-level declared
    /// resource serves a pathful endpoint as an "origin" audience.
    #[tokio::test]
    async fn origin_level_resource_audience_serves_pathful_endpoint() {
        const NOTION_PRM: &str = "https://srv.test/.well-known/oauth-protected-resource/mcp";
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 401, None, ""),
            (
                NOTION_PRM,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": "https://srv.test",
                    "authorization_servers": ["https://srv.test/tenant"],
                    "scopes_supported": ["default"],
                })),
            ),
            (
                "https://srv.test/.well-known/oauth-authorization-server/tenant",
                200,
                None,
                &json_response(&serde_json::json!({
                    "issuer": "https://srv.test/tenant",
                    "authorization_endpoint": ORIGIN_AUTHORIZE,
                    "token_endpoint": ORIGIN_TOKEN,
                    "registration_endpoint": ORIGIN_REGISTER,
                })),
            ),
            (
                ORIGIN_REGISTER,
                200,
                None,
                &json_response(&serde_json::json!({ "client_id": "origin-client" })),
            ),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "origin-access" })),
            ),
        ]);
        let ui = test_ui();
        let credentials = mcp_login(&http, &config("origin", ORIGIN_URL), &ui)
            .await
            .unwrap();
        match &credentials {
            AuthCredential::Oauth {
                access,
                resource,
                issuer,
                audience_mode,
                ..
            } => {
                assert_eq!(access, "origin-access");
                assert_eq!(resource.as_deref(), Some("https://srv.test"));
                assert_eq!(issuer.as_deref(), Some("https://srv.test/tenant"));
                assert_eq!(audience_mode.as_deref(), Some("origin"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The declared origin-level audience went out on the authorization
        // URL.
        let auth_url = Url::parse(&ui.auth_url.lock().unwrap()).unwrap();
        let resource = auth_url
            .query_pairs()
            .find(|(key, _)| key == "resource")
            .map(|(_, value)| value.to_string());
        assert_eq!(resource.as_deref(), Some("https://srv.test"));
    }

    /// Origin-mode credentials refresh against the origin-level binding;
    /// an audience-mode drift against current discovery requires re-login.
    #[tokio::test]
    async fn refresh_validates_audience_modes() {
        const NOTION_PRM: &str = "https://srv.test/.well-known/oauth-protected-resource/mcp";
        const DECLARED: &str = "https://srv.test";
        // A credential factory: the enum is not a struct, so variant
        // rebuilds spell every field.
        let reissued_oauth =
            |resource: Option<&str>, audience_mode: Option<&str>| AuthCredential::Oauth {
                access: "origin-access".to_string(),
                refresh: Some("origin-refresh".to_string()),
                expires: 0,
                account_id: None,
                endpoint: Some(ORIGIN_URL.to_string()),
                token_endpoint: Some(ORIGIN_TOKEN.to_string()),
                client_id: Some("origin-client".to_string()),
                resource: resource.map(str::to_string),
                issuer: Some("https://srv.test/tenant".to_string()),
                audience_mode: audience_mode.map(str::to_string),
                enterprise_url: None,
            };
        let credentials = reissued_oauth(Some(DECLARED), Some("origin"));
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 401, None, ""),
            (
                NOTION_PRM,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": DECLARED,
                    "authorization_servers": ["https://srv.test/tenant"],
                })),
            ),
            (
                "https://srv.test/.well-known/oauth-authorization-server/tenant",
                200,
                None,
                &json_response(&serde_json::json!({
                    "issuer": "https://srv.test/tenant",
                    "authorization_endpoint": ORIGIN_AUTHORIZE,
                    "token_endpoint": ORIGIN_TOKEN,
                })),
            ),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "origin-access-2",
                    "expires_in": 1800,
                })),
            ),
        ]);
        // The origin-mode grant refreshes through the origin-level binding.
        let refreshed = mcp_refresh_token(&http, &config("origin", ORIGIN_URL), &credentials)
            .await
            .unwrap();
        match &refreshed {
            AuthCredential::Oauth {
                access,
                resource,
                audience_mode,
                ..
            } => {
                assert_eq!(access, "origin-access-2");
                assert_eq!(resource.as_deref(), Some(DECLARED));
                assert_eq!(audience_mode.as_deref(), Some("origin"));
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
        // The refresh request carried the stored origin-level audience.
        let token_request = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|(url, _)| url == ORIGIN_TOKEN)
            .cloned()
            .unwrap();
        assert!(token_request
            .1
            .unwrap()
            .contains("resource=https%3A%2F%2Fsrv.test"));

        // (The TS audience-mode equality fences on re-discovery — legacy
        // must re-discover as "exact", non-legacy modes must match — are
        // migration fences: classification is a pure function of the
        // endpoint and the declared resource, so a well-formed discovery
        // can never drift modes for the same stored binding. They stay
        // ported, unreachable by construction.)

        // Legacy credentials (no stored audience mode) pin to the canonical
        // endpoint: an origin-level stored resource is refused at the
        // binding check before any request leaves.
        let legacy = reissued_oauth(Some(DECLARED), None);
        let error = mcp_refresh_token(&http, &config("origin", ORIGIN_URL), &legacy)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("not bound to https://srv.test/mcp"),
            "{error}"
        );

        // Legacy credentials whose stored resource is the canonical
        // endpoint refresh under "exact" re-discovery.
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 401, None, ""),
            (
                NOTION_PRM,
                200,
                None,
                &json_response(&serde_json::json!({
                    "resource": ORIGIN_URL,
                    "authorization_servers": ["https://srv.test/tenant"],
                })),
            ),
            (
                "https://srv.test/.well-known/oauth-authorization-server/tenant",
                200,
                None,
                &json_response(&serde_json::json!({
                    "issuer": "https://srv.test/tenant",
                    "authorization_endpoint": ORIGIN_AUTHORIZE,
                    "token_endpoint": ORIGIN_TOKEN,
                })),
            ),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({ "access_token": "exact-access" })),
            ),
        ]);
        let legacy_exact = reissued_oauth(Some(ORIGIN_URL), None);
        let refreshed = mcp_refresh_token(&http, &config("origin", ORIGIN_URL), &legacy_exact)
            .await
            .unwrap();
        match &refreshed {
            AuthCredential::Oauth {
                access,
                audience_mode,
                ..
            } => {
                assert_eq!(access, "exact-access");
                assert!(audience_mode.is_none());
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn refresh_preserves_prior_refresh_token_on_empty_string_and_keeps_short_lived_tokens_valid(
    ) {
        let http = ScriptedHttp::new(vec![
            (ORIGIN_URL, 404, None, ""),
            (
                "https://srv.test/.well-known/oauth-protected-resource/mcp",
                404,
                None,
                "",
            ),
            (ORIGIN_META_URL, 200, None, &json_response(&origin_meta())),
            (
                ORIGIN_TOKEN,
                200,
                None,
                &json_response(&serde_json::json!({
                    "access_token": "short-lived-access",
                    "refresh_token": "",
                    "expires_in": 300
                })),
            ),
        ]);
        let prior = AuthCredential::Oauth {
            access: "expired".to_string(),
            refresh: Some("prior-refresh".to_string()),
            expires: 0,
            account_id: None,
            endpoint: Some(ORIGIN_URL.to_string()),
            token_endpoint: Some(ORIGIN_TOKEN.to_string()),
            client_id: Some("client-1".to_string()),
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        };
        let refreshed = mcp_refresh_token(&http, &config("origin", ORIGIN_URL), &prior)
            .await
            .unwrap();
        match refreshed {
            AuthCredential::Oauth {
                access,
                refresh,
                expires,
                ..
            } => {
                assert_eq!(access, "short-lived-access");
                assert_eq!(
                    refresh.as_deref(),
                    Some("prior-refresh"),
                    "an empty refresh_token in the response must not wipe the prior refresh token"
                );
                assert!(
                    expires > now_ms(),
                    "a 300s access token must not be stored already-expired (expires={expires}, now={})",
                    now_ms()
                );
            }
            other => panic!("oauth credential expected, got {other:?}"),
        }
    }
}
