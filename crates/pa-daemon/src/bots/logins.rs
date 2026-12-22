//! Owner logins for bots: subscription logins (Anthropic, Codex, Copilot,
//! xAI) and the bearer tokens of remote HTTP MCP servers (`mcp:<server>`).
//! A bot never holds a login's tokens. Each login's access token is one stable
//! platform secret per Prime account and provider, and a header rule sets
//! it on the provider's API host, outside the sandbox. The guest holds an
//! OAuth record of the right shape with a placeholder access token, a
//! far-future expiry, and no refresh token, so it never refreshes.
//!
//! The Mac refreshes the login through its own auth storage, which every
//! local session also uses. Refresh tokens rotate, so no second refresher
//! exists: a refresh here is the Mac's refresh. A refresh updates the
//! secret's value; the rules keep the same name, and the platform applies
//! the new value within 60 seconds.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use base64::Engine as _;
use pa_core::auth::{
    AuthCredential, AuthStorage, ANTHROPIC_PROVIDER_ID, GITHUB_COPILOT_PROVIDER_ID,
    OPENAI_CODEX_PROVIDER_ID, XAI_PROVIDER_ID,
};
use pa_sandbox::HeaderRule;
use serde_json::Value;

use super::credentials::{key_fingerprint, GUEST_API_KEY_PLACEHOLDER};
use super::platform::BotPlatform;
use super::secrets::MAX_SECRET_BYTES;

/// The subscription logins a bot can use.
pub const LOGIN_PROVIDERS: [&str; 4] = [
    ANTHROPIC_PROVIDER_ID,
    OPENAI_CODEX_PROVIDER_ID,
    GITHUB_COPILOT_PROVIDER_ID,
    XAI_PROVIDER_ID,
];

/// A login is refreshed when less than this remains.
const REFRESH_MARGIN_MS: i64 = 10 * 60 * 1000;
/// How often the refresher checks the logins of running bots.
pub const REFRESH_TICK: Duration = Duration::from_secs(60);
/// The guest's expiry (2100-01-01): the guest never refreshes.
const GUEST_EXPIRES_MS: i64 = 4_102_444_800_000;
/// The auth storage prefix of MCP server logins.
pub const MCP_PREFIX: &str = "mcp:";

/// The error a bot's turn ends with once its owner's login expired.
#[must_use]
pub fn expired_message(provider: &str) -> String {
    format!("the owner's {provider} login expired; log in again on the Mac")
}

/// The rule hosts a subscription login rides: a nested child's provider
/// check requires one of them in the inherited rules, so a login the owner
/// revoked (its rule left the sandbox policy) refuses the child even
/// though the guest's stale auth record remains. Copilot enterprise URLs
/// differ; the standard host still proves the standard login.
#[must_use]
pub fn login_rule_hosts(provider: &str) -> &'static [&'static str] {
    match provider {
        ANTHROPIC_PROVIDER_ID => &["api.anthropic.com"],
        OPENAI_CODEX_PROVIDER_ID => &["chatgpt.com"],
        GITHUB_COPILOT_PROVIDER_ID => &[
            "api.individual.githubcopilot.com",
            "api.business.githubcopilot.com",
            "api.githubcopilot.com",
        ],
        XAI_PROVIDER_ID => &["api.x.ai"],
        _ => &[],
    }
}

/// One login's secrets (name, value), header rules, and guest record.
#[derive(Debug, Clone, PartialEq)]
pub struct LoginInjection {
    pub provider: String,
    pub secrets: Vec<(String, String)>,
    pub rules: BTreeMap<String, HeaderRule>,
    pub guest: AuthCredential,
}

/// One login this Mac holds: its provider id, whether bots get it, and
/// its stored endpoint when it is an MCP server login.
#[derive(Debug, Clone)]
struct StoredLogin {
    provider: String,
    inject: bool,
    endpoint: Option<String>,
}

/// A provider id as a platform secret name part: uppercase letters and
/// digits, everything else an underscore.
fn name_part(provider: &str) -> String {
    provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// The access-token secret of `provider` for the Prime account `owner`.
/// The name never changes: a refresh updates the value.
#[must_use]
pub fn secret_name(provider: &str, owner: &str) -> String {
    format!("PRIME_AGENT_LOGIN_{}_{owner}", name_part(provider))
}

/// The two secrets of a Codex login, scoped to its account: the names
/// carry the account id's fingerprint, so a changed account id writes a
/// new pair instead of half-updating the old one. A failed upload then
/// leaves the previous pair — bearer and account id together — in use
/// until the bot's rules move to the new names.
#[must_use]
pub fn codex_secret_names(provider: &str, owner: &str, account: &str) -> [String; 2] {
    let account_part = super::sha256_hex(account.as_bytes())[..8].to_ascii_uppercase();
    let token = format!("{}_{account_part}", secret_name(provider, owner));
    let account_secret = format!("{token}_ACCOUNT");
    [token, account_secret]
}

/// The access-token secret of an MCP server login. The name carries the
/// id and the endpoint: server names that differ only in punctuation or
/// case stay apart, and reconnecting a server to a different endpoint
/// writes a new secret instead of overwriting the old one's token — a
/// bot's create-time rule for the old endpoint keeps sending the old
/// endpoint's token.
#[must_use]
pub fn mcp_secret_name(provider: &str, endpoint: &str, owner: &str) -> String {
    let id = mcp_name_part(provider);
    let id_hash = super::sha256_hex(provider.as_bytes())[..8].to_ascii_uppercase();
    let endpoint_hash = super::sha256_hex(endpoint.as_bytes())[..8].to_ascii_uppercase();
    format!("PRIME_AGENT_LOGIN_{id}_{id_hash}_{endpoint_hash}_{owner}")
}

/// The MCP login secret name before it carried the endpoint. Rules a
/// sandbox created before that change still name it, so the fresh token
/// is written under both names until every rule moved.
#[must_use]
pub fn legacy_mcp_secret_name(provider: &str, owner: &str) -> String {
    let id = mcp_name_part(provider);
    let id_hash = super::sha256_hex(provider.as_bytes())[..8].to_ascii_uppercase();
    format!("PRIME_AGENT_LOGIN_{id}_{id_hash}_{owner}")
}

/// Whether the platform secret `name` is one of the login secrets
/// [`injection`] writes for `provider` and the Prime account `owner`,
/// whatever account or endpoint named it: the plain name and its legacy
/// Codex `_ACCOUNT` pair, the account-scoped Codex pair, and an MCP
/// login's names with or without the endpoint hash.
fn is_login_secret_of(name: &str, provider: &str, owner: &str) -> bool {
    if provider.starts_with(MCP_PREFIX) {
        let unqualified = legacy_mcp_secret_name(provider, owner);
        let stem = &unqualified[..unqualified.len() - owner.len()];
        return name == unqualified
            || name
                .strip_prefix(stem)
                .and_then(|rest| rest.strip_suffix(&format!("_{owner}")))
                .is_some_and(|endpoint_hash| endpoint_hash.len() == 8);
    }
    name.strip_prefix(&secret_name(provider, owner))
        .is_some_and(|rest| {
            let rest = rest.strip_suffix("_ACCOUNT").unwrap_or(rest);
            // Empty, or the `_` and 8-character account hash.
            rest.is_empty() || (rest.len() == 9 && rest.starts_with('_'))
        })
}

/// The id part of an MCP secret name, truncated so the whole name fits
/// the platform's 255-character limit even with the hashes and the
/// owner fingerprint. Longer ids collide only in their truncation,
/// which the id hash keeps apart.
fn mcp_name_part(provider: &str) -> String {
    const ID_BUDGET: usize = 200;
    let id = name_part(provider);
    if id.len() > ID_BUDGET {
        id[..ID_BUDGET].to_string()
    } else {
        id
    }
}

fn secret_ref(name: &str) -> String {
    format!("${{prime.secrets.{name}}}")
}

fn rule(host: &str, headers: &[(&str, String)]) -> BTreeMap<String, HeaderRule> {
    BTreeMap::from([(
        host.to_string(),
        HeaderRule {
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), value.clone()))
                .collect(),
        },
    )])
}

fn guest_record(access: String) -> AuthCredential {
    AuthCredential::Oauth {
        access,
        refresh: None,
        expires: GUEST_EXPIRES_MS,
        account_id: None,
        enterprise_url: None,
        endpoint: None,
        token_endpoint: None,
        client_id: None,
        resource: None,
        issuer: None,
        audience_mode: None,
    }
}

/// A Codex access token in shape (the request reads the account id from
/// it) that carries only the placeholder.
fn placeholder_codex_token() -> String {
    let segment = |value: &Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
    };
    format!(
        "{}.{}.{GUEST_API_KEY_PLACEHOLDER}",
        segment(&serde_json::json!({ "alg": "none" })),
        segment(&serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": GUEST_API_KEY_PLACEHOLDER }
        })),
    )
}

/// The host of a URL.
fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#', ':']).next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// What `provider`'s login puts on the platform and in the guest. `None`
/// for a credential that is not a login, a Codex login without an account
/// id, or a token past the platform's secret size. The names stay the
/// same when the token rotates; a Codex pair is account-scoped
/// ([`codex_secret_names`]), so a changed account id moves the pair —
/// and the legacy un-scoped pair keeps the fresh token too, so a bot
/// provisioned before the scoped names keeps working until its next
/// rules push moves it onto them.
#[must_use]
pub fn injection(
    provider: &str,
    owner: &str,
    credential: &AuthCredential,
) -> Option<LoginInjection> {
    if provider.starts_with(MCP_PREFIX) {
        return mcp_injection(provider, owner, credential);
    }
    let AuthCredential::Oauth {
        access,
        account_id,
        enterprise_url,
        ..
    } = credential
    else {
        return None;
    };
    if access.is_empty() || access.len() > MAX_SECRET_BYTES {
        return None;
    }
    let name = secret_name(provider, owner);
    let bearer = format!("Bearer {}", secret_ref(&name));
    let mut secrets = vec![(name, access.clone())];
    let (rules, guest) = match provider {
        ANTHROPIC_PROVIDER_ID => (
            rule("api.anthropic.com", &[("Authorization", bearer)]),
            // The `sk-ant-oat` prefix selects the subscription request shape.
            guest_record(format!("sk-ant-oat01-{GUEST_API_KEY_PLACEHOLDER}")),
        ),
        OPENAI_CODEX_PROVIDER_ID => {
            let account = account_id.clone().filter(|account| !account.is_empty())?;
            let [token, account_secret] = codex_secret_names(provider, owner, &account);
            let rules = rule(
                "chatgpt.com",
                &[
                    ("Authorization", format!("Bearer {}", secret_ref(&token))),
                    ("chatgpt-account-id", secret_ref(&account_secret)),
                ],
            );
            // A bot provisioned before the account-scoped names still runs
            // rules that reference the legacy pair: the fresh token reaches
            // them too, until the bot's next rules push moves it onto the
            // scoped names.
            let legacy = secret_name(provider, owner);
            secrets = vec![
                (token, access.clone()),
                (account_secret, account.clone()),
                (legacy.clone(), access.clone()),
                (format!("{legacy}_ACCOUNT"), account),
            ];
            let mut guest = guest_record(placeholder_codex_token());
            if let AuthCredential::Oauth { account_id, .. } = &mut guest {
                *account_id = Some(GUEST_API_KEY_PLACEHOLDER.to_string());
            }
            (rules, guest)
        }
        GITHUB_COPILOT_PROVIDER_ID => {
            // The token names its API endpoint; the guest's placeholder keeps
            // that part, so the guest calls the same host.
            let base =
                pa_ai::oauth::get_github_copilot_base_url(Some(access), enterprise_url.as_deref());
            let host = url_host(&base)?;
            let mut placeholder = format!("tid={GUEST_API_KEY_PLACEHOLDER}");
            if let Some(proxy) = access.split(';').find(|part| part.starts_with("proxy-ep=")) {
                placeholder = format!("{placeholder};{proxy}");
            }
            let mut guest = guest_record(placeholder);
            if let AuthCredential::Oauth {
                enterprise_url: guest_enterprise,
                ..
            } = &mut guest
            {
                guest_enterprise.clone_from(enterprise_url);
            }
            (rule(&host, &[("Authorization", bearer)]), guest)
        }
        XAI_PROVIDER_ID => (
            rule("api.x.ai", &[("Authorization", bearer)]),
            guest_record(GUEST_API_KEY_PLACEHOLDER.to_string()),
        ),
        _ => return None,
    };
    Some(LoginInjection {
        provider: provider.to_string(),
        secrets,
        rules,
        guest,
    })
}

/// The host of an MCP endpoint the platform can set headers on: HTTPS on
/// port 443.
fn mcp_host(endpoint: &str) -> Option<String> {
    let rest = endpoint.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = match authority.rsplit_once(':') {
        Some((host, "443")) => host,
        Some(_) => return None,
        None => authority,
    };
    (!host.is_empty() && !authority.contains('@')).then(|| host.to_ascii_lowercase())
}

/// An MCP server login: its bearer token on the endpoint's host. The guest
/// record keeps the endpoint binding, so the guest sends the placeholder
/// only to that server.
fn mcp_injection(
    provider: &str,
    owner: &str,
    credential: &AuthCredential,
) -> Option<LoginInjection> {
    let (token, endpoint, guest) = match credential {
        AuthCredential::Oauth {
            access,
            endpoint: Some(endpoint),
            client_id,
            resource,
            issuer,
            audience_mode,
            ..
        } => {
            let mut guest = guest_record(GUEST_API_KEY_PLACEHOLDER.to_string());
            if let AuthCredential::Oauth {
                endpoint: guest_endpoint,
                client_id: guest_client,
                resource: guest_resource,
                issuer: guest_issuer,
                audience_mode: guest_audience,
                ..
            } = &mut guest
            {
                *guest_endpoint = Some(endpoint.clone());
                guest_client.clone_from(client_id);
                guest_resource.clone_from(resource);
                guest_issuer.clone_from(issuer);
                guest_audience.clone_from(audience_mode);
            }
            (access, endpoint, guest)
        }
        AuthCredential::McpStaticToken {
            bearer,
            endpoint: Some(endpoint),
        } => (
            bearer,
            endpoint,
            AuthCredential::McpStaticToken {
                bearer: GUEST_API_KEY_PLACEHOLDER.to_string(),
                endpoint: Some(endpoint.clone()),
            },
        ),
        _ => return None,
    };
    if token.is_empty() || token.len() > MAX_SECRET_BYTES {
        return None;
    }
    let host = mcp_host(endpoint)?;
    let name = mcp_secret_name(provider, endpoint, owner);
    // Rules that predate the endpoint-qualified name keep reading the
    // unqualified secret, so the fresh token is written under both
    // names until every rule moved.
    let unqualified = legacy_mcp_secret_name(provider, owner);
    Some(LoginInjection {
        provider: provider.to_string(),
        rules: rule(
            &host,
            &[("Authorization", format!("Bearer {}", secret_ref(&name)))],
        ),
        secrets: vec![(name, token.clone()), (unqualified, token.clone())],
        guest,
    })
}

/// The platform secrets `provider`'s stored credential gave bots: the
/// login's injection names (an MCP login's legacy name included), or the
/// API key's single name. Empty when the credential type never reaches
/// bots.
fn revoked_secret_names(
    provider: &str,
    owner: &str,
    credential: &AuthCredential,
) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = injection(provider, owner, credential)
        .map(|injected| {
            injected
                .secrets
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<String>>()
        })
        .unwrap_or_default()
        .into_iter()
        .collect();
    if matches!(credential, AuthCredential::ApiKey { .. }) {
        names.insert(super::credentials::api_key_secret_name(provider, owner));
    }
    names
}

/// Delete the platform secrets `provider`'s stored credential gave bots,
/// so a logged-out or removed login, static token, or API key stops
/// reaching them (the header rules inject nothing once the secret is
/// gone). The credential is the one the logout is about to remove; the
/// caller reads it before its own removal. Returns the deleted count.
///
/// # Errors
///
/// Returns an error when the platform secret list or a delete fails.
pub async fn revoke_login_secrets<T: pa_sandbox::SandboxTransport>(
    client: &pa_sandbox::PrimeSandboxClient<T>,
    provider: &str,
    owner: &str,
    credential: Option<&AuthCredential>,
) -> anyhow::Result<usize> {
    let Some(credential) = credential else {
        return Ok(0);
    };
    let names = revoked_secret_names(provider, owner, credential);
    if names.is_empty() {
        return Ok(0);
    }
    let mut deleted = 0;
    for secret in client.list_secrets().await? {
        if names.contains(&secret.name) {
            client.delete_secret(&secret.id).await?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// One read of a login.
#[derive(Debug, Clone, PartialEq)]
pub enum Login {
    /// Valid, and not due for a refresh.
    Fresh(AuthCredential),
    /// Due, but the refresh failed; still valid until it expires.
    Stale(AuthCredential),
    /// Expired, and the refresh failed: the grant stays for a later refresh.
    Expired,
    /// No login: the auth storage holds no token for the provider.
    LoggedOut,
}

/// Whether a token is due: less than [`REFRESH_MARGIN_MS`] or a quarter of
/// its life remains. `obtained` is when this process first saw the token.
#[must_use]
pub fn refresh_due(expires: i64, obtained: i64, now: i64) -> bool {
    let left = expires - now;
    left < REFRESH_MARGIN_MS || left.saturating_mul(4) < expires - obtained
}

/// Read `provider`'s login, refreshing it first when it is due. The refresh
/// runs through the auth storage's own refresh, under its single-flight gate
/// and file lock, like a local session's refresh.
///
/// # Errors
/// Returns an error when the auth storage could not be read: a failed read
/// is not a logout.
pub fn read_login(
    auth: &mut AuthStorage,
    provider: &str,
    obtained: Option<i64>,
    now: i64,
) -> Result<Login> {
    if let Some(error) = auth.load_error() {
        bail!("the auth storage could not be read: {error}");
    }
    let credential = auth.get_all().credential(provider);
    if let Some(token @ AuthCredential::McpStaticToken { .. }) = credential {
        return Ok(Login::Fresh(token));
    }
    let Some(credential @ AuthCredential::Oauth { expires, .. }) = credential else {
        return Ok(Login::LoggedOut);
    };
    let obtained = obtained.unwrap_or(now);
    if !refresh_due(expires, obtained, now) {
        return Ok(Login::Fresh(credential));
    }
    // Due from here on: the refresh runs when the token expires before then.
    // Once a token is already expired, any peer-refreshed credential valid
    // beyond `REFRESH_MARGIN_MS` satisfies the gate without double-spending a
    // rotating refresh token.
    let due_at = if expires <= now {
        now.saturating_add(REFRESH_MARGIN_MS)
    } else {
        now.saturating_add(REFRESH_MARGIN_MS.max(expires.saturating_sub(obtained) / 4))
    };
    Ok(match auth.refresh_oauth_ahead(provider, due_at) {
        // A token valid now is fresh, even when it expires before the
        // next due date: the refresh ran, and reading it as stale would
        // keep publishing the older token it just replaced.
        Some(refreshed @ AuthCredential::Oauth { expires, .. }) if expires > now => {
            Login::Fresh(refreshed)
        }
        _ if now < expires => Login::Stale(credential),
        _ => Login::Expired,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Builds the auth storage one login is read from (blocking): the storage
/// local sessions use, with the refresh of that login's kind.
pub type AuthSource = Arc<dyn Fn(&str) -> AuthStorage + Send + Sync>;

#[derive(Default)]
struct LoginState {
    /// Provider -> (access token fingerprint, when it was first seen).
    seen: HashMap<String, (String, i64)>,
    /// Secret name -> fingerprint of the value the platform holds.
    pushed: HashMap<String, String>,
    stale: BTreeSet<String>,
    expired: BTreeSet<String>,
    warned: BTreeSet<String>,
}

/// The logins injected into the bots of one Mac, and their refresher.
pub struct Logins {
    platform: Arc<dyn BotPlatform>,
    agent_dir: PathBuf,
    auth: AuthSource,
    state: Mutex<LoginState>,
    /// One flight per provider: a read and its secret uploads finish before
    /// the next read starts, so an older token never overwrites a newer one.
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// True while the refresher task runs.
    pub(super) refresher: Mutex<bool>,
}

/// One MCP server login a sandbox may still take: the login's provider
/// id and the rule host its endpoint would ride. The caller decides the
/// host fit before the login is refreshed, so a login that does not fit
/// never has its token uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCandidate {
    pub provider: String,
    pub host: String,
}

/// What [`Logins::prepare`] gives a new sandbox.
#[derive(Debug, Default)]
pub struct Prepared {
    /// The subscription logins, their rules, and their guest records.
    pub providers: Vec<String>,
    pub rules: BTreeMap<String, HeaderRule>,
    pub guest: BTreeMap<String, AuthCredential>,
    /// The MCP server logins the plan requires (a bot's own provider),
    /// refreshed here. The rest wait as [`Prepared::mcp_candidates`].
    pub mcp: Vec<LoginInjection>,
    /// The MCP server logins the sandbox may still take, unrefreshed.
    /// They come last: past the platform's host limit they are the first
    /// left out, and a login left out is never refreshed or uploaded.
    pub mcp_candidates: Vec<McpCandidate>,
    /// The guest `mcpServers` entries of the user-declared MCP servers
    /// among the required ones.
    pub mcp_servers: BTreeMap<String, Value>,
    /// The connection records (no tokens) of the catalog connections among
    /// the required ones, aliases such as `linear-2` included, so the
    /// guest resolves them.
    pub mcp_connections: BTreeMap<String, Value>,
}

/// The connection records in `agent_dir`'s `mcp-connections.json`, by id.
fn mcp_connection_records(agent_dir: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(agent_dir.join("mcp-connections.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|file| file.get("connections")?.as_object().cloned())
        .unwrap_or_default()
}

/// The `mcpServers` settings of `agent_dir` (global scope).
fn user_mcp_servers(agent_dir: &Path) -> HashMap<String, pa_core::mcp::McpServerConfig> {
    pa_core::settings::SettingsManager::create(agent_dir, agent_dir)
        .global_settings()
        .mcp_servers
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(server, config)| Some((server, serde_json::from_value(config).ok()?)))
        .collect()
}

/// The user-declared MCP servers and the connection records: the inputs
/// of the shared `mcp:<id>` on/off rule
/// (`pa_core::mcp::mcp_login_enabled`) and the guest entries.
pub(super) fn mcp_rule_inputs(
    agent_dir: &Path,
) -> (
    HashMap<String, pa_core::mcp::McpServerConfig>,
    serde_json::Map<String, Value>,
) {
    (
        user_mcp_servers(agent_dir),
        mcp_connection_records(agent_dir),
    )
}

/// A connection id to its service id, from the connection records.
pub(super) fn connection_services(
    records: &serde_json::Map<String, Value>,
) -> HashMap<String, String> {
    records
        .iter()
        .filter_map(|(id, record)| {
            Some((id.clone(), record.get("serviceId")?.as_str()?.to_string()))
        })
        .collect()
}

/// The guest's entry for a user-declared HTTP server, bound to the login's
/// endpoint. It carries no headers, token variables, or client secret.
/// The owner's tool restrictions ride along: a tool the owner turned off
/// stays off inside the bot, even though the header rule still carries
/// the owner's token for the server.
fn guest_mcp_server(config: &pa_core::mcp::McpServerConfig, endpoint: &str) -> Option<Value> {
    let pa_core::mcp::McpServerConfig::Http {
        url,
        oauth,
        enabled_tools,
        disabled_tools,
        ..
    } = config
    else {
        return None;
    };
    (url == endpoint).then(|| {
        let mut entry = serde_json::json!({ "type": "http", "url": url });
        if *oauth == Some(true) {
            entry["oauth"] = Value::Bool(true);
        }
        if let Some(tools) = enabled_tools {
            entry["enabledTools"] = serde_json::json!(tools);
        }
        if let Some(tools) = disabled_tools {
            entry["disabledTools"] = serde_json::json!(tools);
        }
        entry
    })
}

/// The auth storage for `provider`'s login in `agent_dir`.
fn auth_storage(agent_dir: &Path, provider: &str) -> AuthStorage {
    if !provider.starts_with(MCP_PREFIX) {
        return AuthStorage::create(agent_dir);
    }
    let dir = agent_dir.to_path_buf();
    let servers: pa_core::mcp::UserServersFn = Arc::new(move || Some(user_mcp_servers(&dir)));
    AuthStorage::create_with_oauth(agent_dir, Arc::new(pa_core::mcp::McpOAuth::new(servers)))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Logins {
    #[must_use]
    pub fn new(platform: Arc<dyn BotPlatform>, agent_dir: &Path) -> Self {
        let dir = agent_dir.to_path_buf();
        Self::with_auth(
            platform,
            agent_dir,
            Arc::new(move |provider| auth_storage(&dir, provider)),
        )
    }

    #[must_use]
    pub fn with_auth(platform: Arc<dyn BotPlatform>, agent_dir: &Path, auth: AuthSource) -> Self {
        Self {
            platform,
            agent_dir: agent_dir.to_path_buf(),
            auth,
            state: Mutex::default(),
            flights: Mutex::default(),
            refresher: Mutex::new(false),
        }
    }

    /// The logins this Mac holds, each with whether bots get it
    /// (`bots.inject.<provider>`, on by default) and, for an MCP server
    /// login, its stored endpoint: the subscription logins, then the MCP
    /// server logins with an endpoint.
    async fn stored(&self) -> Vec<StoredLogin> {
        let (auth, agent_dir) = (Arc::clone(&self.auth), self.agent_dir.clone());
        tokio::task::spawn_blocking(move || {
            let stored = auth("").get_all();
            let settings = pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir);
            let subscriptions = LOGIN_PROVIDERS.into_iter().filter(|provider| {
                matches!(
                    stored.credential(provider),
                    Some(AuthCredential::Oauth { .. })
                )
            });
            let mcp = stored.0.keys().filter(|provider| {
                provider.starts_with(MCP_PREFIX)
                    && matches!(
                        stored.credential(provider),
                        Some(
                            AuthCredential::Oauth {
                                endpoint: Some(_),
                                ..
                            } | AuthCredential::McpStaticToken {
                                endpoint: Some(_),
                                ..
                            }
                        )
                    )
            });
            subscriptions
                .chain(mcp.map(String::as_str))
                .map(|provider| {
                    let endpoint =
                        stored
                            .credential(provider)
                            .and_then(|credential| match credential {
                                AuthCredential::Oauth { endpoint, .. }
                                | AuthCredential::McpStaticToken { endpoint, .. } => endpoint,
                                AuthCredential::ApiKey { .. } => None,
                            });
                    StoredLogin {
                        inject: settings.get_bots_inject(provider),
                        provider: provider.to_string(),
                        endpoint,
                    }
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// The logins for a new sandbox: each subscription login refreshed
    /// when due, its secrets on the platform. The MCP server logins the
    /// plan does not require wait as candidates
    /// ([`Prepared::mcp_candidates`]): the caller decides the host fit
    /// and refreshes only the ones that fit ([`Logins::prepare_mcp`]).
    /// A bot whose model runs on a login (`provider`) fails when that
    /// login cannot be injected; other logins are left out with a
    /// warning.
    ///
    /// # Errors
    /// Returns an error when `provider`'s login is off, expired, or its
    /// secret cannot be set.
    pub async fn prepare(&self, provider: &str) -> Result<Prepared> {
        let mut prepared = Prepared::default();
        let stored = self.stored().await;
        let (user_servers, records) = if stored
            .iter()
            .any(|login| login.provider.starts_with(MCP_PREFIX))
        {
            let agent_dir = self.agent_dir.clone();
            tokio::task::spawn_blocking(move || mcp_rule_inputs(&agent_dir)).await?
        } else {
            (HashMap::new(), serde_json::Map::new())
        };
        let services = connection_services(&records);
        for login in stored {
            let required = login.provider == provider;
            // The shared on/off rule: a user-declared server's `enabled`
            // flag, and a disabled built-in service's whole connection
            // set, aliases included.
            let enabled = login
                .provider
                .strip_prefix(MCP_PREFIX)
                .is_none_or(|server| {
                    pa_core::mcp::mcp_login_enabled(server, &user_servers, &services)
                });
            if !login.inject || !enabled {
                if required {
                    bail!(
                        "a bot on {provider} needs the owner's {provider} login, \
                         and bots.inject.{provider} is off"
                    );
                }
                continue;
            }
            // An MCP login the plan does not require waits as a
            // candidate: the caller decides the host fit before its
            // token is uploaded.
            if let (Some(_), Some(endpoint), false) = (
                login.provider.strip_prefix(MCP_PREFIX),
                login.endpoint.as_deref(),
                required,
            ) {
                if let Some(host) = mcp_host(endpoint) {
                    prepared.mcp_candidates.push(McpCandidate {
                        provider: login.provider.clone(),
                        host,
                    });
                    continue;
                }
            }
            match self.refresh(&login.provider).await {
                Ok(Some(injection)) => {
                    if let Some(server) = login.provider.strip_prefix(MCP_PREFIX) {
                        let endpoint = match &injection.guest {
                            AuthCredential::Oauth { endpoint, .. }
                            | AuthCredential::McpStaticToken { endpoint, .. } => endpoint.clone(),
                            AuthCredential::ApiKey { .. } => None,
                        };
                        if let Some(config) = user_servers.get(server) {
                            if let Some(entry) =
                                endpoint.and_then(|endpoint| guest_mcp_server(config, &endpoint))
                            {
                                prepared.mcp_servers.insert(server.to_string(), entry);
                            }
                        } else if let Some(record) = records.get(server) {
                            prepared
                                .mcp_connections
                                .insert(server.to_string(), record.clone());
                        }
                        prepared.mcp.push(injection);
                        continue;
                    }
                    prepared.rules.extend(injection.rules);
                    prepared
                        .guest
                        .insert(login.provider.clone(), injection.guest);
                    prepared.providers.push(login.provider);
                }
                Ok(None) if required => bail!(expired_message(&login.provider)),
                Ok(None) => {}
                Err(error) if required => {
                    return Err(
                        error.context(format!("the {} login is not injected", login.provider))
                    )
                }
                Err(error) => {
                    eprintln!(
                        "bot credentials: the {} login is not injected: {error:#}",
                        login.provider
                    );
                }
            }
        }
        Ok(prepared)
    }

    /// Refresh the MCP candidates the caller picked and put their
    /// secrets on the platform. A candidate the fit left home is never
    /// refreshed, so its token never reaches the platform. Returns the
    /// injections with the guest `mcpServers` entries and connection
    /// records they carry, and the picked candidates that did not
    /// inject — each already reported with its own reason (an endpoint
    /// move, a failed refresh, an expired login) — so the caller frees
    /// their host slots for the next candidate without re-reporting
    /// them as cap exclusions.
    ///
    /// # Errors
    /// Returns an error when the settings the entries are built from
    /// cannot be read.
    pub async fn prepare_mcp(
        &self,
        picked: &[McpCandidate],
    ) -> Result<(
        Vec<LoginInjection>,
        BTreeMap<String, Value>,
        BTreeMap<String, Value>,
        Vec<McpCandidate>,
    )> {
        let (user_servers, records) = {
            let agent_dir = self.agent_dir.clone();
            tokio::task::spawn_blocking(move || mcp_rule_inputs(&agent_dir)).await?
        };
        let mut injections = Vec::new();
        let mut mcp_servers = BTreeMap::new();
        let mut mcp_connections = BTreeMap::new();
        let mut not_injected = Vec::new();
        for candidate in picked {
            match self.refresh(&candidate.provider).await {
                Ok(Some(injection)) => {
                    // The refresh can land on a different endpoint than
                    // the one the fit reserved: that host was never
                    // checked against the rules, so the login stays home
                    // instead of landing on it.
                    if injection.rules.keys().any(|host| host != &candidate.host) {
                        eprintln!(
                            "bot credentials: the {} login moved endpoints; \
                             it is not injected this pass",
                            candidate.provider
                        );
                        not_injected.push(candidate.clone());
                        continue;
                    }
                    let Some(server) = candidate.provider.strip_prefix(MCP_PREFIX) else {
                        continue;
                    };
                    let endpoint = match &injection.guest {
                        AuthCredential::Oauth { endpoint, .. }
                        | AuthCredential::McpStaticToken { endpoint, .. } => endpoint.clone(),
                        AuthCredential::ApiKey { .. } => None,
                    };
                    if let Some(config) = user_servers.get(server) {
                        if let Some(entry) =
                            endpoint.and_then(|endpoint| guest_mcp_server(config, &endpoint))
                        {
                            mcp_servers.insert(server.to_string(), entry);
                        }
                    } else if let Some(record) = records.get(server) {
                        mcp_connections.insert(server.to_string(), record.clone());
                    }
                    injections.push(injection);
                }
                Ok(None) => not_injected.push(candidate.clone()),
                Err(error) => {
                    eprintln!(
                        "bot credentials: the {} login is not injected: {error:#}",
                        candidate.provider
                    );
                    not_injected.push(candidate.clone());
                }
            }
        }
        Ok((injections, mcp_servers, mcp_connections, not_injected))
    }

    /// Refresh each of `providers` when due and update the secrets that
    /// changed. A failure keeps the current secret and warns once.
    pub async fn tick(&self, providers: &BTreeSet<String>) {
        for provider in providers {
            if let Err(error) = self.refresh(provider).await {
                self.warn_once(provider, &format!("its secret was not updated: {error:#}"));
            }
        }
    }

    /// Read one login (refreshing it when due) and put its secrets on the
    /// platform when they changed. `None` once it expired.
    async fn refresh(&self, provider: &str) -> Result<Option<LoginInjection>> {
        let flight = Arc::clone(lock(&self.flights).entry(provider.to_string()).or_default());
        let _flight = flight.lock().await;
        let now = now_ms();
        let seen = lock(&self.state).seen.get(provider).cloned();
        let (auth, owned) = (Arc::clone(&self.auth), provider.to_string());
        let login = tokio::task::spawn_blocking(move || {
            let mut storage = auth(&owned);
            // Reuse `seen_at` only while `auth.json` still holds the same
            // access token: if a peer process on the host already refreshed
            // it, treat the new token as first seen at `now` so we push it to
            // Prime Secrets without spending another refresh token.
            let obtained =
                seen.and_then(|(seen_fp, at)| match storage.get_all().credential(&owned) {
                    Some(AuthCredential::Oauth { access, .. })
                        if key_fingerprint(&access) == seen_fp =>
                    {
                        Some(at)
                    }
                    _ => None,
                });
            read_login(&mut storage, &owned, obtained, now)
        })
        .await??;
        let credential = match login {
            Login::Fresh(credential) => {
                let mut state = lock(&self.state);
                state.stale.remove(provider);
                state.expired.remove(provider);
                credential
            }
            Login::Stale(credential) => {
                lock(&self.state).stale.insert(provider.to_string());
                self.warn_once(
                    provider,
                    "the refresh failed; bots keep the current token until it expires",
                );
                credential
            }
            login @ (Login::Expired | Login::LoggedOut) => {
                {
                    let mut state = lock(&self.state);
                    state.stale.insert(provider.to_string());
                    state.expired.insert(provider.to_string());
                }
                self.warn_once(provider, "it expired; log in again on the Mac");
                // An expired login's secrets stay: its grant may still
                // refresh. A logged-out login (an MCP static token never
                // expires) must not stay on the platform for the rules
                // naming it. The names come from the platform's list, not
                // this process's memory, so a logout while the daemon was
                // down is cleaned up too; a failure is retried on the next
                // tick.
                if login == Login::Expired {
                    return Ok(None);
                }
                let names = super::manager::retry(|| self.platform.secret_names()).await?;
                for name in names
                    .iter()
                    .filter(|name| is_login_secret_of(name, provider, self.platform.owner()))
                {
                    super::manager::retry(|| self.platform.delete_secret(name)).await?;
                    lock(&self.state).pushed.remove(name);
                }
                return Ok(None);
            }
        };
        let (AuthCredential::Oauth { access, .. }
        | AuthCredential::McpStaticToken { bearer: access, .. }) = &credential
        else {
            return Ok(None);
        };
        {
            let mut state = lock(&self.state);
            let fingerprint = key_fingerprint(access);
            if state
                .seen
                .get(provider)
                .is_none_or(|(seen, _)| *seen != fingerprint)
            {
                state.seen.insert(provider.to_string(), (fingerprint, now));
            }
        }
        let Some(injection) = injection(provider, self.platform.owner(), &credential) else {
            bail!("the {provider} login cannot be injected");
        };
        for (name, value) in &injection.secrets {
            let fingerprint = key_fingerprint(value);
            if lock(&self.state).pushed.get(name) == Some(&fingerprint) {
                continue;
            }
            // Retried like every other platform write: one blip must not
            // fail a subscription-login bot's spawn or defer its token
            // update to the next tick.
            super::manager::retry(|| {
                self.platform
                    .put_secret(name, value, "Prime Agent bot login")
            })
            .await?;
            lock(&self.state).pushed.insert(name.clone(), fingerprint);
        }
        // Warn again only after a full recovery: a fresh login whose upload
        // keeps failing warns once.
        if !lock(&self.state).stale.contains(provider) {
            lock(&self.state).warned.remove(provider);
        }
        Ok(Some(injection))
    }

    fn warn_once(&self, provider: &str, what: &str) {
        if lock(&self.state).warned.insert(provider.to_string()) {
            eprintln!("pa-daemon: bots: the {provider} login: {what}");
        }
    }

    /// The logins among `providers` that failed to refresh or expired.
    #[must_use]
    pub fn stale(&self, providers: &[String]) -> Vec<String> {
        let state = lock(&self.state);
        providers
            .iter()
            .filter(|provider| state.stale.contains(*provider))
            .cloned()
            .collect()
    }

    /// The error for a bot on `provider` once that login expired.
    #[must_use]
    pub fn expired(&self, provider: &str) -> Option<String> {
        lock(&self.state)
            .expired
            .contains(provider)
            .then(|| expired_message(provider))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use pa_core::auth::{AuthStorageData, OAuthIntegration};
    use serde_json::json;

    use super::*;
    use crate::bots::tests::{spec, FakePlatform};
    use crate::bots::{BotManager, BotRefresh};

    /// An OAuth integration whose refresh hands out the next scripted
    /// credential, or fails when none is scripted.
    #[derive(Default)]
    struct ScriptedRefresh(Mutex<Option<AuthCredential>>, Mutex<usize>);

    impl ScriptedRefresh {
        fn calls(&self) -> usize {
            *self.1.lock().unwrap()
        }
    }

    impl OAuthIntegration for ScriptedRefresh {
        fn api_key_for(&self, _provider: &str, credential: &AuthCredential) -> Option<String> {
            match credential {
                AuthCredential::Oauth { access, .. } => Some(access.clone()),
                _ => None,
            }
        }

        fn refresh(
            &self,
            _provider: &str,
            _stored: &AuthStorageData,
        ) -> Result<AuthCredential, String> {
            *self.1.lock().unwrap() += 1;
            self.0
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| "no scripted refresh".to_string())
        }
    }

    fn login(access: &str, refresh: &str, expires: i64) -> AuthCredential {
        let mut credential = guest_record(access.to_string());
        if let AuthCredential::Oauth {
            refresh: stored,
            expires: stored_expires,
            ..
        } = &mut credential
        {
            *stored = Some(refresh.to_string());
            *stored_expires = expires;
        }
        credential
    }

    fn write_auth(dir: &Path, provider: &str, credential: &AuthCredential) {
        let document = json!({ provider: credential });
        std::fs::write(dir.join("auth.json"), document.to_string()).unwrap();
    }

    fn stored(dir: &Path, provider: &str) -> AuthCredential {
        AuthStorage::create(dir)
            .get_all()
            .credential(provider)
            .unwrap()
    }

    fn logins(dir: &Path, platform: &Arc<FakePlatform>, refresh: &Arc<ScriptedRefresh>) -> Logins {
        let (dir_owned, refresh) = (dir.to_path_buf(), Arc::clone(refresh));
        Logins::with_auth(
            Arc::clone(platform) as Arc<dyn BotPlatform>,
            dir,
            Arc::new(move |_: &str| {
                AuthStorage::create_with_oauth(&dir_owned, Arc::clone(&refresh) as Arc<_>)
            }),
        )
    }

    const MINUTE: i64 = 60_000;

    /// A logout deletes every secret the login put on the platform (an MCP
    /// static token never expires, so nothing else would end it), also
    /// after a daemon restart, and a new login puts them back. A
    /// teammate's login secret stays.
    #[tokio::test]
    async fn a_logout_deletes_the_login_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let auth = json!({
            "anthropic": login("a-1", "r-1", now_ms() + 480 * MINUTE),
            "mcp:alpha": AuthCredential::McpStaticToken {
                bearer: "alpha-token".into(),
                endpoint: Some("https://alpha.example.org/mcp".into()),
            },
        });
        std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
        let logins = logins(dir.path(), &platform, &refresh);
        let providers = BTreeSet::from(["anthropic".to_string(), "mcp:alpha".to_string()]);
        logins.tick(&providers).await;
        assert!(platform.state().secrets.len() >= 2);
        let teammate = secret_name("anthropic", "TEAMMATE");
        platform
            .state()
            .secrets
            .insert(teammate.clone(), "t-1".to_string());

        // A restarted daemon remembers nothing it wrote.
        let logins = self::logins(dir.path(), &platform, &refresh);
        std::fs::write(dir.path().join("auth.json"), "{}").unwrap();
        logins.tick(&providers).await;
        assert_eq!(
            platform.state().secrets.keys().collect::<Vec<_>>(),
            [&teammate]
        );

        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 480 * MINUTE),
        );
        logins.tick(&providers).await;
        assert_eq!(
            platform.state().secrets[&secret_name("anthropic", "OWNER")],
            "a-1"
        );
    }

    /// Each provider's login secrets, whatever account or endpoint named
    /// them, and no other provider's or owner's.
    #[test]
    fn login_secrets_match_their_provider_and_owner_only() {
        let codex = OPENAI_CODEX_PROVIDER_ID;
        let legacy = secret_name(codex, "OWNER");
        let [token, account] = codex_secret_names(codex, "OWNER", "acct-1");
        let mcp = "mcp:alpha";
        for (name, provider) in [
            (legacy.clone(), codex),
            (format!("{legacy}_ACCOUNT"), codex),
            (token, codex),
            (account, codex),
            (
                mcp_secret_name(mcp, "https://alpha.example.org/mcp", "OWNER"),
                mcp,
            ),
            (legacy_mcp_secret_name(mcp, "OWNER"), mcp),
        ] {
            assert!(is_login_secret_of(&name, provider, "OWNER"), "{name}");
        }
        for (name, provider) in [
            (secret_name(codex, "TEAMMATE"), codex),
            (secret_name(ANTHROPIC_PROVIDER_ID, "OWNER"), codex),
            (
                mcp_secret_name("mcp:beta", "https://alpha.example.org/mcp", "OWNER"),
                mcp,
            ),
            (
                mcp_secret_name(mcp, "https://alpha.example.org/mcp", "TEAMMATE"),
                mcp,
            ),
        ] {
            assert!(!is_login_secret_of(&name, provider, "OWNER"), "{name}");
        }
    }

    /// An auth storage that cannot be read is not a logout: the login
    /// secrets stay on the platform.
    #[tokio::test]
    async fn an_unreadable_auth_storage_keeps_the_login_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 480 * MINUTE),
        );
        let logins = logins(dir.path(), &platform, &refresh);
        let providers = BTreeSet::from(["anthropic".to_string()]);
        logins.tick(&providers).await;
        let name = secret_name("anthropic", "OWNER");
        assert_eq!(platform.state().secrets[&name], "a-1");

        std::fs::write(dir.path().join("auth.json"), "{ not json").unwrap();
        logins.tick(&providers).await;
        assert_eq!(platform.state().secrets[&name], "a-1");
        assert_eq!(logins.expired("anthropic"), None);
    }

    #[tokio::test]
    async fn a_due_login_refreshes_on_the_mac_and_updates_the_same_secret() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 5 * MINUTE),
        );
        *refresh.0.lock().unwrap() = Some(login("a-2", "r-2", now_ms() + 480 * MINUTE));
        let logins = logins(dir.path(), &platform, &refresh);

        let prepared = logins.prepare("anthropic").await.unwrap();
        let name = secret_name("anthropic", "OWNER");
        assert_eq!(platform.state().secrets[&name], "a-2");
        // The rotated refresh token stays in the Mac's auth storage.
        let AuthCredential::Oauth { refresh: kept, .. } = stored(dir.path(), "anthropic") else {
            panic!("the login stays OAuth");
        };
        assert_eq!(kept.as_deref(), Some("r-2"));
        assert_eq!(
            prepared.rules["api.anthropic.com"].headers["Authorization"],
            format!("Bearer ${{prime.secrets.{name}}}")
        );

        // Nothing due, nothing changed: no update.
        let providers = BTreeSet::from(["anthropic".to_string()]);
        logins.tick(&providers).await;
        assert_eq!(platform.state().secret_puts, 1);

        // Due again: one update of the same secret name.
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-2", "r-2", now_ms() + 3 * MINUTE),
        );
        *refresh.0.lock().unwrap() = Some(login("a-3", "r-3", now_ms() + 480 * MINUTE));
        logins.tick(&providers).await;
        let state = platform.state();
        assert_eq!(state.secret_puts, 2);
        assert_eq!(state.secrets.keys().collect::<Vec<_>>(), [&name]);
        assert_eq!(state.secrets[&name], "a-3");
    }

    /// A refresh that handed back a token valid now is fresh, even when
    /// it expires before the next due date: reading it as stale would
    /// keep publishing the older token the refresh just replaced.
    #[test]
    fn a_refreshed_token_valid_now_is_fresh_even_before_the_next_due_date() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now + 10 * MINUTE),
        );
        // The refreshed token outlives `now` but not the next due date.
        let refresh = Arc::new(ScriptedRefresh::default());
        *refresh.0.lock().unwrap() = Some(login("a-2", "r-2", now + 30 * MINUTE));
        let mut auth = AuthStorage::create_with_oauth(dir.path(), Arc::clone(&refresh) as Arc<_>);
        let read = read_login(&mut auth, "anthropic", Some(now - 470 * MINUTE), now).unwrap();
        assert!(
            matches!(read, Login::Fresh(_)),
            "a token valid now is fresh: {read:?}"
        );
    }

    /// A Codex login's two secrets are named for its account, so a
    /// changed account id writes a new pair: a failed upload leaves the
    /// previous pair — bearer and account id together — in use.
    #[test]
    fn a_codex_login_pair_is_named_for_its_account() {
        let mut credential = login("codex-1", "r-1", now_ms() + MINUTE);
        let AuthCredential::Oauth { account_id, .. } = &mut credential else {
            panic!("the login is OAuth");
        };
        *account_id = Some("acct-1".to_string());
        let [token, account_secret] =
            codex_secret_names(OPENAI_CODEX_PROVIDER_ID, "OWNER", "acct-1");
        assert_eq!(account_secret, format!("{token}_ACCOUNT"));
        // A changed account id moves the whole pair, never half of it.
        let [moved, moved_account] =
            codex_secret_names(OPENAI_CODEX_PROVIDER_ID, "OWNER", "acct-2");
        assert_ne!(moved, token);
        assert_ne!(moved_account, account_secret);
        // The plan references exactly that pair, and keeps the legacy
        // un-scoped pair written with the same values: a bot provisioned
        // before the scoped names still reads them.
        let injected = injection(OPENAI_CODEX_PROVIDER_ID, "OWNER", &credential).unwrap();
        assert_eq!(injected.secrets[0].0, token);
        assert_eq!(injected.secrets[1].0, account_secret);
        let legacy = secret_name(OPENAI_CODEX_PROVIDER_ID, "OWNER");
        assert_eq!(injected.secrets[2].0, legacy);
        assert_eq!(injected.secrets[3].0, format!("{legacy}_ACCOUNT"));
        assert_eq!(
            injected.secrets[2].1, injected.secrets[0].1,
            "the fresh token"
        );
        assert_eq!(
            injected.secrets[3].1, injected.secrets[1].1,
            "the account id"
        );
        assert_eq!(
            injected.rules["chatgpt.com"].headers["Authorization"],
            format!("Bearer ${{prime.secrets.{token}}}")
        );
        assert_eq!(
            injected.rules["chatgpt.com"].headers["chatgpt-account-id"],
            format!("${{prime.secrets.{account_secret}}}")
        );
    }

    /// A transient failure of a login secret write is retried like every
    /// other platform write, so one blip does not defer the token update
    /// to the next tick.
    #[tokio::test]
    async fn a_login_secret_write_retries_a_transient_failure() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 5 * MINUTE),
        );
        *refresh.0.lock().unwrap() = Some(login("a-2", "r-2", now_ms() + 480 * MINUTE));
        let logins = logins(dir.path(), &platform, &refresh);
        platform.state().fail_next_secret_put = true;

        logins.prepare("anthropic").await.unwrap();

        let state = platform.state();
        assert_eq!(state.secret_puts, 2, "the failed put was retried");
        assert_eq!(state.secrets[&secret_name("anthropic", "OWNER")], "a-2");
    }

    #[test]
    fn the_guest_gets_a_placeholder_login_without_a_refresh_token() {
        let copilot = AuthCredential::Oauth {
            access: "tid=real;exp=1;proxy-ep=proxy.business.githubcopilot.com;sku=x".into(),
            refresh: Some("gho_real".into()),
            expires: 1,
            account_id: None,
            enterprise_url: None,
            endpoint: None,
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
        };
        let mut codex = login("codex-access", "codex-refresh", 1);
        if let AuthCredential::Oauth { account_id, .. } = &mut codex {
            *account_id = Some("acct-1".into());
        }
        for (provider, credential, host) in [
            (
                "anthropic",
                login("ant-access", "ant-refresh", 1),
                "api.anthropic.com",
            ),
            ("openai-codex", codex, "chatgpt.com"),
            ("github-copilot", copilot, "api.business.githubcopilot.com"),
            ("xai", login("xai-access", "xai-refresh", 1), "api.x.ai"),
        ] {
            let injection = injection(provider, "OWNER", &credential).unwrap();
            assert_eq!(
                injection.rules.keys().collect::<Vec<_>>(),
                [host],
                "{provider}"
            );
            let AuthCredential::Oauth {
                access,
                refresh,
                expires,
                ..
            } = &injection.guest
            else {
                panic!("{provider}: the guest record is OAuth");
            };
            assert_eq!(*refresh, None, "{provider}");
            assert_eq!(*expires, GUEST_EXPIRES_MS, "{provider}");
            let guest = serde_json::to_string(&injection.guest).unwrap();
            assert!(
                !guest.contains("real") && !guest.contains("-access"),
                "{provider}"
            );
            assert!(access.contains(GUEST_API_KEY_PLACEHOLDER), "{provider}");
        }
        // Codex: the account id rides the same host rule as a second secret.
        let codex = injection("openai-codex", "OWNER", &{
            let mut codex = login("codex-access", "codex-refresh", 1);
            if let AuthCredential::Oauth { account_id, .. } = &mut codex {
                *account_id = Some("acct-1".into());
            }
            codex
        })
        .unwrap();
        let [token, account] = codex_secret_names("openai-codex", "OWNER", "acct-1");
        assert_eq!(codex.secrets[0].0, token);
        assert_eq!(codex.secrets[1], (account.clone(), "acct-1".to_string()));
        assert_eq!(
            codex.rules["chatgpt.com"].headers["chatgpt-account-id"],
            format!("${{prime.secrets.{account}}}")
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_secret_until_the_login_expires() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 5 * MINUTE),
        );
        let logins = logins(dir.path(), &platform, &refresh);
        let providers = BTreeSet::from(["anthropic".to_string()]);

        logins.tick(&providers).await;
        let name = secret_name("anthropic", "OWNER");
        assert_eq!(platform.state().secrets[&name], "a-1");
        assert_eq!(logins.stale(&["anthropic".to_string()]), ["anthropic"]);
        assert_eq!(logins.expired("anthropic"), None);

        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() - MINUTE),
        );
        logins.tick(&providers).await;
        assert_eq!(
            logins.expired("anthropic").unwrap(),
            "the owner's anthropic login expired; log in again on the Mac"
        );
        assert_eq!(platform.state().secret_puts, 1);
    }

    #[tokio::test]
    async fn a_resumed_bot_finds_its_refreshed_login() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 480 * MINUTE),
        );
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let mut bot = spec(&format!("bot-{}", uuid::Uuid::new_v4().simple()));
        bot.model = Some("anthropic/claude-sonnet-4-5".into());
        let record = manager.spawn(&bot).await.unwrap();
        manager.pause(&record.bot_id).await.unwrap();

        // The token is due when the bot wakes.
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 5 * MINUTE),
        );
        *refresh.0.lock().unwrap() = Some(login("a-2", "r-2", now_ms() + 480 * MINUTE));
        manager.ensure_running(&record.bot_id).await.unwrap();
        let state = platform.state();
        let name = secret_name("anthropic", "OWNER");
        assert_eq!(state.secrets_at_resume.len(), 1);
        assert_eq!(state.secrets_at_resume[0][&name], "a-2");
    }

    #[tokio::test]
    async fn a_bot_on_a_login_gets_its_rule_label_and_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        write_auth(
            dir.path(),
            "anthropic",
            &login("a-1", "r-1", now_ms() + 480 * MINUTE),
        );
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let mut bot = spec("bot-login");
        bot.model = Some("anthropic/claude-sonnet-4-5".into());
        let record = manager.spawn(&bot).await.unwrap();
        assert_eq!(record.logins, ["anthropic"]);
        let state = platform.state();
        let create = &state.creates[0];
        assert!(create
            .labels
            .contains(&"prime-agent-bot-login:anthropic".to_string()));
        assert!(create.network_rules.contains_key("api.anthropic.com"));
        let (_, env) = state
            .execs
            .iter()
            .find(|(_, env)| env.contains_key("BOT_AUTH_JSON"))
            .unwrap();
        let auth: Value = serde_json::from_str(&env["BOT_AUTH_JSON"]).unwrap();
        assert_eq!(auth["anthropic"]["type"], "oauth");
        assert!(auth["anthropic"].get("refresh").is_none_or(Value::is_null));
        assert!(!env["BOT_AUTH_JSON"].contains("a-1"));
    }

    fn mcp_login(endpoint: &str, access: &str) -> Value {
        let mut credential = login(access, "mcp-refresh", now_ms() + 480 * MINUTE);
        if let AuthCredential::Oauth {
            endpoint: stored, ..
        } = &mut credential
        {
            *stored = Some(endpoint.to_string());
        }
        serde_json::to_value(credential).unwrap()
    }

    #[tokio::test]
    async fn past_the_host_limit_mcp_logins_are_left_out_first() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        platform.state().key_hosts = 30;
        let refresh = Arc::new(ScriptedRefresh::default());
        let auth = json!({
            "anthropic": login("a-1", "r-1", now_ms() + 480 * MINUTE),
            "mcp:alpha": mcp_login("https://alpha.example.org/mcp", "alpha-token"),
            "mcp:beta": mcp_login("https://beta.example.org/mcp", "beta-token"),
            "mcp:gamma": mcp_login("https://gamma.example.org/mcp", "gamma-token"),
        });
        std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
        let connections = json!({ "version": 1, "connections": {
            "beta": { "connectionId": "beta", "serviceId": "beta", "endpoint": "https://beta.example.org/mcp" },
        } });
        std::fs::write(
            dir.path().join("mcp-connections.json"),
            connections.to_string(),
        )
        .unwrap();
        let settings = json!({ "mcpServers": { "alpha": {
            "type": "http", "url": "https://alpha.example.org/mcp", "oauth": true,
            "clientSecret": "client-secret",
            "enabledTools": ["issue.create", "issue.list"],
            "disabledTools": ["issue.delete"],
        }, "gamma": {
            "type": "http", "url": "https://gamma.example.org/mcp", "enabled": false,
        } } });
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let mut bot = spec("bot-mcp");
        bot.model = Some("anthropic/claude-sonnet-4-5".into());
        let record = manager.spawn(&bot).await.unwrap();

        // 30 key hosts + Anthropic + alpha = 32: beta stays home.
        assert_eq!(record.logins, ["anthropic", "mcp:alpha"]);
        let state = platform.state();
        let rules = &state.creates[0].network_rules;
        assert_eq!(rules.len(), 32);
        assert!(rules.contains_key("alpha.example.org"));
        assert!(!rules.contains_key("beta.example.org"));
        let (_, env) = state
            .execs
            .iter()
            .find(|(_, env)| env.contains_key("BOT_AUTH_JSON"))
            .unwrap();
        let guest: Value = serde_json::from_str(&env["BOT_AUTH_JSON"]).unwrap();
        assert_eq!(guest["mcp:alpha"]["access"], GUEST_API_KEY_PLACEHOLDER);
        assert_eq!(
            guest["mcp:alpha"]["endpoint"],
            "https://alpha.example.org/mcp"
        );
        assert!(guest.get("mcp:beta").is_none());
        // A server with `enabled: false` is never read for the bot.
        assert!(!state.secrets.contains_key(&mcp_secret_name(
            "mcp:gamma",
            "https://gamma.example.org/mcp",
            "OWNER"
        )));
        // The fit is decided before the refresh: the login that stayed
        // home never had its token uploaded.
        assert!(!state.secrets.contains_key(&mcp_secret_name(
            "mcp:beta",
            "https://beta.example.org/mcp",
            "OWNER"
        )));
        assert_eq!(
            state.secrets.keys().cloned().collect::<Vec<_>>(),
            [
                secret_name("anthropic", "OWNER"),
                mcp_secret_name("mcp:alpha", "https://alpha.example.org/mcp", "OWNER"),
                legacy_mcp_secret_name("mcp:alpha", "OWNER"),
            ]
        );
        // The unqualified secret holds the same fresh token, so a
        // sandbox whose rules predate the endpoint-qualified name keeps
        // working.
        assert_eq!(
            state.secrets[&legacy_mcp_secret_name("mcp:alpha", "OWNER")],
            state.secrets[&mcp_secret_name("mcp:alpha", "https://alpha.example.org/mcp", "OWNER")]
        );
        // The user-declared server is declared in the guest, without its
        // client secret, and the owner's tool restrictions ride along.
        let servers: Value = serde_json::from_str(&env["BOT_MCP_SERVERS"]).unwrap();
        assert_eq!(
            servers,
            json!({ "alpha": {
                "type": "http", "url": "https://alpha.example.org/mcp", "oauth": true,
                "enabledTools": ["issue.create", "issue.list"],
                "disabledTools": ["issue.delete"],
            } })
        );
        // Beta's connection record goes only with its login, which stayed home.
        assert!(!env.contains_key("BOT_MCP_CONNECTIONS"));
    }

    /// A disabled built-in service turns its alias connections off in a
    /// bot: the shared on/off rule covers both a user-declared server's
    /// own flag and a reserved shadow, so `linear-2` follows `linear`.
    #[tokio::test]
    async fn a_disabled_builtin_service_turns_its_alias_off() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let auth = json!({
            "mcp:linear-2": mcp_login("https://mcp.linear.app/mcp", "linear-token"),
        });
        std::fs::write(dir.path().join("auth.json"), auth.to_string()).unwrap();
        let connections = json!({ "version": 1, "connections": {
            "linear-2": { "connectionId": "linear-2", "serviceId": "linear", "endpoint": "https://mcp.linear.app/mcp" },
        } });
        std::fs::write(
            dir.path().join("mcp-connections.json"),
            connections.to_string(),
        )
        .unwrap();
        let settings = json!({ "mcpServers": { "linear": {
            "type": "http", "url": "https://mcp.linear.app/mcp", "enabled": false,
        } } });
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let record = manager.spawn(&spec("bot-alias")).await.unwrap();
        assert!(record.logins.is_empty());
        assert!(platform.state().secrets.is_empty());
    }

    /// The MCP secret name carries the endpoint: reconnecting a server
    /// to a different host writes a new secret, and the old one keeps
    /// the old host's token for the bots whose rules still name it.
    #[test]
    fn mcp_secret_names_carry_the_endpoint() {
        let endpoint = "https://alpha.example.org/mcp";
        // Names that differ only in punctuation get distinct secrets.
        assert_ne!(
            mcp_secret_name("mcp:foo-bar", endpoint, "OWNER"),
            mcp_secret_name("mcp:foo_bar", endpoint, "OWNER")
        );
        // The same id on two endpoints gets two secrets.
        assert_ne!(
            mcp_secret_name("mcp:foo", endpoint, "OWNER"),
            mcp_secret_name("mcp:foo", "https://other.example.org/mcp", "OWNER")
        );
        // A long server name still fits the platform's 255-character
        // limit, and the truncation cannot collide: the id hash keeps
        // long ids apart.
        let long = format!("mcp:{}", "s".repeat(400));
        let long_name = mcp_secret_name(&long, endpoint, "OWNER");
        assert!(long_name.len() <= 255, "{}", long_name.len());
        assert!(long_name.starts_with("PRIME_AGENT_LOGIN_MCP_S"));
        assert!(long_name.ends_with("_OWNER"));
        // The same id and endpoint share one name across owners' refreshes.
        assert_eq!(
            mcp_secret_name("mcp:foo", endpoint, "OWNER"),
            mcp_secret_name("mcp:foo", endpoint, "OWNER")
        );
        // The injection's secret follows its endpoint, and the
        // unqualified name rides along with the same token.
        let credential =
            serde_json::from_value::<AuthCredential>(mcp_login(endpoint, "token")).unwrap();
        let injection = super::mcp_injection("mcp:foo", "OWNER", &credential).unwrap();
        assert_eq!(
            injection.secrets[0].0,
            mcp_secret_name("mcp:foo", endpoint, "OWNER")
        );
        assert_eq!(
            injection.secrets[1],
            (
                legacy_mcp_secret_name("mcp:foo", "OWNER"),
                "token".to_string()
            )
        );
        assert_ne!(injection.secrets[0].0, injection.secrets[1].0);
        let moved = serde_json::from_value::<AuthCredential>(mcp_login(
            "https://other.example.org/mcp",
            "token",
        ))
        .unwrap();
        let moved = super::mcp_injection("mcp:foo", "OWNER", &moved).unwrap();
        assert_ne!(moved.secrets[0].0, injection.secrets[0].0);
        assert_eq!(
            moved.rules.keys().collect::<Vec<_>>(),
            ["other.example.org"]
        );
    }

    /// A candidate whose refresh fails frees its host slot in the same
    /// pass: the next login that fits takes it, so a broken login never
    /// wastes the platform's host limit on a sandbox that cannot use it.
    #[tokio::test]
    async fn a_failed_mcp_candidate_frees_its_host_slot() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        platform.state().key_hosts = 30;
        let refresh = Arc::new(ScriptedRefresh::default());
        // Alpha is expired: the refresh cannot hand out a token.
        let mut alpha = mcp_login("https://alpha.example.org/mcp", "alpha-token");
        alpha["expires"] = json!(now_ms() - MINUTE);
        let mut document = serde_json::Map::new();
        document.insert(
            "anthropic".to_string(),
            serde_json::to_value(login("a-1", "r-1", now_ms() + 480 * MINUTE)).unwrap(),
        );
        document.insert("mcp:alpha".to_string(), alpha);
        document.insert(
            "mcp:beta".to_string(),
            mcp_login("https://beta.example.org/mcp", "beta-token"),
        );
        std::fs::write(
            dir.path().join("auth.json"),
            Value::Object(document).to_string(),
        )
        .unwrap();
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let mut bot = spec("bot-slot");
        bot.model = Some("anthropic/claude-sonnet-4-5".into());
        let record = manager.spawn(&bot).await.unwrap();

        // Alpha expired and freed its slot; beta took it in the same pass.
        assert_eq!(record.logins, ["anthropic", "mcp:beta"]);
        let state = platform.state();
        let rules = &state.creates[0].network_rules;
        assert_eq!(rules.len(), 32);
        assert!(rules.contains_key("beta.example.org"));
        assert!(!rules.contains_key("alpha.example.org"));
        assert!(state.secrets.contains_key(&mcp_secret_name(
            "mcp:beta",
            "https://beta.example.org/mcp",
            "OWNER"
        )));
        assert!(!state.secrets.contains_key(&mcp_secret_name(
            "mcp:alpha",
            "https://alpha.example.org/mcp",
            "OWNER"
        )));
    }

    /// A login whose refresh lands on a different endpoint than the one
    /// the host fit reserved stays home: its new host was never checked
    /// against the rules.
    #[tokio::test]
    async fn a_login_that_moves_endpoints_stays_home() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        // The stored login is due and points at alpha; the scripted
        // refresh hands out a credential for the other host.
        let mut due = mcp_login("https://alpha.example.org/mcp", "alpha-token");
        due["expires"] = json!(now_ms() + 3 * MINUTE);
        due["refresh"] = json!("alpha-refresh");
        *refresh.0.lock().unwrap() = Some(
            serde_json::from_value(mcp_login("https://other.example.org/mcp", "alpha-token-2"))
                .unwrap(),
        );
        let mut document = serde_json::Map::new();
        document.insert("mcp:alpha".to_string(), due);
        document.insert(
            "anthropic".to_string(),
            serde_json::to_value(login("a-1", "r-1", now_ms() + 480 * MINUTE)).unwrap(),
        );
        std::fs::write(
            dir.path().join("auth.json"),
            Value::Object(document).to_string(),
        )
        .unwrap();
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let mut bot = spec("bot-move");
        bot.model = Some("anthropic/claude-sonnet-4-5".into());
        let record = manager.spawn(&bot).await.unwrap();

        assert_eq!(record.logins, ["anthropic"]);
        let state = platform.state();
        let rules = &state.creates[0].network_rules;
        assert!(!rules.contains_key("alpha.example.org"));
        assert!(!rules.contains_key("other.example.org"));
    }

    fn mcp_oauth_credential(
        endpoint: &str,
        token_endpoint: &str,
        access: &str,
        refresh: &str,
        expires: i64,
    ) -> AuthCredential {
        AuthCredential::Oauth {
            access: access.to_string(),
            refresh: Some(refresh.to_string()),
            expires,
            account_id: None,
            enterprise_url: None,
            endpoint: Some(endpoint.to_string()),
            token_endpoint: Some(token_endpoint.to_string()),
            client_id: Some("notion-client".to_string()),
            resource: Some(endpoint.to_string()),
            issuer: Some("https://mcp.notion.com".to_string()),
            audience_mode: Some("exact".to_string()),
        }
    }

    /// An expired `mcp:*` OAuth token with a valid refresh token is refreshed
    /// on the host and pushed as a fresh access token (never shipping
    /// `refresh_token` or `tokenEndpoint`). When a peer process on the host
    /// refreshes `auth.json` to a newer valid token, the next tick pushes the
    /// peer-refreshed access token without double-spending a refresh token
    /// against the old token's `seen_at`.
    #[tokio::test]
    async fn expired_mcp_oauth_token_refreshes_on_host_and_pushes_fresh_access_token_without_refresh_token(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let endpoint = "https://mcp.notion.com/mcp";
        let token_endpoint = "https://mcp.notion.com/token";
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-access-1",
                "notion-refresh-1",
                now_ms() - 5 * MINUTE,
            ),
        );
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "notion-access-2",
            "notion-refresh-2",
            now_ms() + 60 * MINUTE,
        ));
        let logins = logins(dir.path(), &platform, &refresh);
        let providers = BTreeSet::from(["mcp:notion".to_string()]);

        logins.tick(&providers).await;

        let name = mcp_secret_name("mcp:notion", endpoint, "OWNER");
        let legacy = legacy_mcp_secret_name("mcp:notion", "OWNER");
        {
            let state = platform.state();
            assert_eq!(
                state.secrets.get(&name).map(String::as_str),
                Some("notion-access-2")
            );
            assert_eq!(
                state.secrets.get(&legacy).map(String::as_str),
                Some("notion-access-2")
            );
            for value in state.secrets.values() {
                assert!(!value.contains("notion-refresh-1"));
                assert!(!value.contains("notion-refresh-2"));
                assert!(!value.contains(token_endpoint));
            }
        }
        assert_eq!(refresh.calls(), 1);
        assert!(logins.stale(&["mcp:notion".to_string()]).is_empty());
        assert_eq!(logins.expired("mcp:notion"), None);
        let AuthCredential::Oauth {
            access: stored_access,
            refresh: stored_refresh,
            ..
        } = stored(dir.path(), "mcp:notion")
        else {
            panic!("stored credential must remain OAuth");
        };
        assert_eq!(stored_access, "notion-access-2");
        assert_eq!(stored_refresh.as_deref(), Some("notion-refresh-2"));

        // Simulate an older `seen_at` from hours ago (e.g. while a bot was
        // paused), and a peer process on the Mac having refreshed `auth.json`
        // to a fresh 50-minute token. The next tick must push the peer's
        // access token without burning another refresh call.
        lock(&logins.state).seen.insert(
            "mcp:notion".to_string(),
            (key_fingerprint("notion-access-2"), now_ms() - 240 * MINUTE),
        );
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-access-3",
                "notion-refresh-3",
                now_ms() + 50 * MINUTE,
            ),
        );
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "notion-access-4",
            "notion-refresh-4",
            now_ms() + 60 * MINUTE,
        ));

        logins.tick(&providers).await;

        assert_eq!(
            refresh.calls(),
            1,
            "a peer-refreshed valid token must not trigger a second refresh using the old token's seen_at"
        );
        assert_eq!(
            platform.state().secrets.get(&name).map(String::as_str),
            Some("notion-access-3"),
            "the peer-refreshed access token must be pushed to Prime Secrets"
        );
    }

    /// A transient refresh failure (near-expiry or expired) must never delete
    /// the existing MCP platform secret, and a subsequent recovery pushes the
    /// fresh access token cleanly.
    #[tokio::test]
    async fn transient_mcp_oauth_refresh_failure_keeps_existing_platform_secret_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let endpoint = "https://mcp.granola.ai/mcp";
        let token_endpoint = "https://mcp.granola.ai/token";
        write_auth(
            dir.path(),
            "mcp:granola",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "granola-access-1",
                "granola-refresh-1",
                now_ms() + 60 * MINUTE,
            ),
        );
        let logins = logins(dir.path(), &platform, &refresh);
        let providers = BTreeSet::from(["mcp:granola".to_string()]);
        let name = mcp_secret_name("mcp:granola", endpoint, "OWNER");
        let legacy = legacy_mcp_secret_name("mcp:granola", "OWNER");

        logins.tick(&providers).await;
        assert_eq!(platform.state().secrets[&name], "granola-access-1");

        // Near-expiry refresh fails transiently: secret stays intact.
        write_auth(
            dir.path(),
            "mcp:granola",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "granola-access-1",
                "granola-refresh-1",
                now_ms() + 3 * MINUTE,
            ),
        );
        logins.tick(&providers).await;
        assert_eq!(platform.state().secrets[&name], "granola-access-1");
        assert_eq!(platform.state().secrets[&legacy], "granola-access-1");
        assert!(platform.state().secret_deletes.is_empty());

        // Expired refresh fails transiently: existing secret is STILL kept (not deleted)
        // and auth.json retains the grant for retry.
        write_auth(
            dir.path(),
            "mcp:granola",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "granola-access-1",
                "granola-refresh-1",
                now_ms() - MINUTE,
            ),
        );
        logins.tick(&providers).await;
        assert_eq!(platform.state().secrets[&name], "granola-access-1");
        assert_eq!(platform.state().secrets[&legacy], "granola-access-1");
        assert!(platform.state().secret_deletes.is_empty());
        assert!(AuthStorage::create(dir.path())
            .get_all()
            .credential("mcp:granola")
            .is_some());

        // Once the transient outage clears, the next tick refreshes and updates the secret.
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "granola-access-2",
            "granola-refresh-2",
            now_ms() + 60 * MINUTE,
        ));
        logins.tick(&providers).await;
        assert_eq!(platform.state().secrets[&name], "granola-access-2");
        assert_eq!(platform.state().secrets[&legacy], "granola-access-2");
        assert!(platform.state().secret_deletes.is_empty());
        assert!(logins.stale(&["mcp:granola".to_string()]).is_empty());
        assert_eq!(logins.expired("mcp:granola"), None);
    }

    /// Resuming a paused bot must refresh expired MCP OAuth tokens and update
    /// Prime Secrets BEFORE `platform.resume` runs, so the fresh token begins
    /// propagating across the resume and bootstrap window, and then start the
    /// periodic refresher once the bot is committed as Running.
    #[tokio::test]
    async fn resume_refreshes_expired_mcp_oauth_token_before_resuming_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let endpoint = "https://mcp.notion.com/mcp";
        let token_endpoint = "https://mcp.notion.com/token";
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-1",
                "notion-r1",
                now_ms() + 60 * MINUTE,
            ),
        );
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let record = manager.spawn(&spec("bot-mcp-resume")).await.unwrap();
        assert_eq!(record.logins, ["mcp:notion"]);
        let name = mcp_secret_name("mcp:notion", endpoint, "OWNER");
        assert_eq!(platform.state().secrets[&name], "notion-1");

        // Pause the bot, then expire the MCP access token on the host.
        manager.pause(&record.bot_id).await.unwrap();
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-1",
                "notion-r1",
                now_ms() - 5 * MINUTE,
            ),
        );
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "notion-2",
            "notion-r2",
            now_ms() + 60 * MINUTE,
        ));

        // Fresh manager simulates no pre-existing refresher task before resume.
        let reloaded = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        reloaded.ensure_running(&record.bot_id).await.unwrap();

        let state = platform.state();
        assert_eq!(state.secrets_at_resume.len(), 1, "sandbox resumed once");
        assert_eq!(
            state.secrets_at_resume[0].get(&name).map(String::as_str),
            Some("notion-2"),
            "fresh MCP access token must be pushed to Prime Secrets before resume_sandbox"
        );
        assert!(
            reloaded.login_refresher_running(),
            "periodic refresher must be running after resume commits Running"
        );
    }

    /// `prime-agent bots refresh` (`refresh_running`) must refresh expiring or
    /// expired MCP OAuth tokens and start the periodic refresher, not just
    /// upgrade the guest binary.
    #[tokio::test]
    async fn refresh_running_refreshes_expired_mcp_oauth_token_and_starts_refresher() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let endpoint = "https://mcp.notion.com/mcp";
        let token_endpoint = "https://mcp.notion.com/token";
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-1",
                "notion-r1",
                now_ms() + 60 * MINUTE,
            ),
        );
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let record = manager.spawn(&spec("bot-mcp-refresh")).await.unwrap();
        let sandbox = record.sandbox_id.clone().unwrap();
        platform.state().guest_states.insert(
            sandbox,
            json!({ "isStreaming": false, "sessionActions": { "queuedCount": 0 } }),
        );

        // Expire the MCP token and use a fresh manager (refresher not yet started).
        write_auth(
            dir.path(),
            "mcp:notion",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "notion-1",
                "notion-r1",
                now_ms() - 5 * MINUTE,
            ),
        );
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "notion-2",
            "notion-r2",
            now_ms() + 60 * MINUTE,
        ));
        let reloaded = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();

        let outcome = reloaded.refresh_running(&record.bot_id).await.unwrap();
        assert!(matches!(outcome, BotRefresh::Refreshed(_)));
        let name = mcp_secret_name("mcp:notion", endpoint, "OWNER");
        assert_eq!(
            platform.state().secrets.get(&name).map(String::as_str),
            Some("notion-2"),
            "refresh_running must refresh expired MCP OAuth tokens"
        );
        assert!(
            reloaded.login_refresher_running(),
            "refresh_running must start the periodic login refresher"
        );
    }

    /// Daemon boot reconcile must collect logins of bots already Running across
    /// a daemon restart, refresh expiring/expired MCP OAuth tokens immediately,
    /// and restart the 60s periodic refresher.
    #[tokio::test]
    async fn reconcile_on_boot_refreshes_running_bot_mcp_oauth_tokens_and_starts_refresher() {
        let dir = tempfile::tempdir().unwrap();
        let platform = Arc::new(FakePlatform::default());
        let refresh = Arc::new(ScriptedRefresh::default());
        let endpoint = "https://mcp.granola.ai/mcp";
        let token_endpoint = "https://mcp.granola.ai/token";
        write_auth(
            dir.path(),
            "mcp:granola",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "granola-1",
                "granola-r1",
                now_ms() + 60 * MINUTE,
            ),
        );
        let manager = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        let record = manager.spawn(&spec("bot-mcp-boot")).await.unwrap();
        assert_eq!(record.logins, ["mcp:granola"]);

        // Simulate daemon restart while the bot stayed Running and its MCP token expired.
        write_auth(
            dir.path(),
            "mcp:granola",
            &mcp_oauth_credential(
                endpoint,
                token_endpoint,
                "granola-1",
                "granola-r1",
                now_ms() - 5 * MINUTE,
            ),
        );
        *refresh.0.lock().unwrap() = Some(mcp_oauth_credential(
            endpoint,
            token_endpoint,
            "granola-2",
            "granola-r2",
            now_ms() + 60 * MINUTE,
        ));
        let restarted = BotManager::with_logins(
            dir.path(),
            Arc::clone(&platform) as Arc<dyn BotPlatform>,
            logins(dir.path(), &platform, &refresh),
        )
        .unwrap();
        assert!(!restarted.login_refresher_running());

        restarted.reconcile_on_boot().await.unwrap();

        let name = mcp_secret_name("mcp:granola", endpoint, "OWNER");
        assert_eq!(
            platform.state().secrets.get(&name).map(String::as_str),
            Some("granola-2"),
            "reconcile_on_boot must refresh expired MCP OAuth tokens for Running bots"
        );
        assert!(
            restarted.login_refresher_running(),
            "reconcile_on_boot must restart the periodic login refresher"
        );
    }

    /// A scripted HTTP platform for the secret-revocation tests: answers
    /// from a queue (the last repeats) and records every request.
    #[derive(Default)]
    struct SecretPlatform {
        answers: std::sync::Mutex<std::collections::VecDeque<serde_json::Value>>,
        requests: std::sync::Mutex<Vec<pa_sandbox::transport::TransportRequest>>,
    }

    impl pa_sandbox::transport::SandboxTransport for &SecretPlatform {
        fn execute(
            &self,
            request: pa_sandbox::transport::TransportRequest,
        ) -> impl std::future::Future<
            Output = Result<pa_sandbox::transport::TransportResponse, pa_sandbox::SandboxError>,
        > + Send {
            self.requests.lock().unwrap().push(request);
            let answer = self
                .answers
                .lock()
                .unwrap()
                .front()
                .cloned()
                .unwrap_or_default();
            std::future::ready(Ok(pa_sandbox::transport::TransportResponse {
                status: 200,
                body: answer.to_string().into_bytes(),
            }))
        }

        fn execute_streaming(
            &self,
            _request: pa_sandbox::transport::TransportRequest,
        ) -> impl std::future::Future<
            Output = Result<pa_sandbox::transport::StreamedResponse, pa_sandbox::SandboxError>,
        > + Send {
            std::future::ready(Ok(pa_sandbox::transport::StreamedResponse {
                status: 500,
                headers: Vec::new(),
                body: pa_sandbox::transport::ResponseChunks::Reqwest(
                    http::Response::new(Vec::<u8>::new()).into(),
                ),
            }))
        }
    }

    fn secret_client(platform: &SecretPlatform) -> pa_sandbox::PrimeSandboxClient<&SecretPlatform> {
        pa_sandbox::PrimeSandboxClient::with_transport(
            platform,
            "prime-key",
            pa_sandbox::ClientOptions {
                base_url: "https://api.test".to_string(),
                team_id: None,
                request_timeout: None,
                allow_insecure_localhost: false,
            },
        )
        .unwrap()
    }

    /// A logged-out login's platform secrets are deleted: the plain
    /// login's stable name, the MCP login's endpoint-qualified and legacy
    /// names, and an API key's single name all go; a teammate's or another
    /// provider's secret stays.
    #[tokio::test]
    async fn a_removed_logins_platform_secrets_are_deleted() {
        let platform = SecretPlatform::default();
        let listed = json!({ "data": [
            { "id": "id-1", "name": secret_name("anthropic", "OWNER") },
            { "id": "id-2", "name": mcp_secret_name("mcp:linear", "https://mcp.linear.app/mcp", "OWNER") },
            { "id": "id-3", "name": legacy_mcp_secret_name("mcp:linear", "OWNER") },
            { "id": "id-4", "name": super::super::credentials::api_key_secret_name("openai", "OWNER") },
            { "id": "id-5", "name": secret_name("anthropic", "TEAMMATE") },
        ] });
        *platform.answers.lock().unwrap() = std::collections::VecDeque::from([listed]);
        let client = secret_client(&platform);

        // A subscription login.
        let login = AuthCredential::Oauth {
            access: "at".to_string(),
            refresh: None,
            expires: i64::MAX,
            account_id: None,
            endpoint: None,
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            audience_mode: None,
            enterprise_url: None,
        };
        let deleted = revoke_login_secrets(&client, "anthropic", "OWNER", Some(&login))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // An MCP login: both its names go.
        let mut mcp = login.clone();
        if let AuthCredential::Oauth {
            endpoint: mcp_endpoint,
            ..
        } = &mut mcp
        {
            *mcp_endpoint = Some("https://mcp.linear.app/mcp".to_string());
        }
        let deleted = revoke_login_secrets(&client, "mcp:linear", "OWNER", Some(&mcp))
            .await
            .unwrap();
        assert_eq!(deleted, 2);

        // An API key.
        let key = AuthCredential::ApiKey {
            key: "sk".to_string(),
            prime_team: None,
        };
        let deleted = revoke_login_secrets(&client, "openai", "OWNER", Some(&key))
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // Every delete named exactly the revoked secret's id, never the
        // teammate's.
        let delete_urls: Vec<String> = platform
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method.as_str() == "DELETE")
            .map(|request| request.url.clone())
            .collect();
        assert_eq!(
            delete_urls,
            [
                "https://api.test/api/v1/secrets/id-1",
                "https://api.test/api/v1/secrets/id-2",
                "https://api.test/api/v1/secrets/id-3",
                "https://api.test/api/v1/secrets/id-4",
            ]
        );

        // A credential that never reached bots deletes nothing.
        let none = revoke_login_secrets(&client, "anthropic", "OWNER", None)
            .await
            .unwrap();
        assert_eq!(none, 0);
    }
}
