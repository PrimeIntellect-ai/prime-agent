use std::path::{Path, PathBuf};

use pa_core::auth::{AuthCredential, AuthSource, AuthStatus};
use pa_core::models::ModelRegistry;
use pa_tui::provider_auth::{
    AuthFlow, AuthStatusIndicator, AuthStatusStyle, AuthType, ProviderAuthCommands,
    ProviderAuthFuture, ProviderAuthOutcome, ProviderRow, ProviderRowsFuture,
    ProviderWarningFuture,
};

const SUBSCRIPTION_PROVIDERS: [(&str, &str); 4] = [
    ("anthropic", "Anthropic (Claude Pro/Max)"),
    ("github-copilot", "GitHub Copilot"),
    ("openai-codex", "ChatGPT Plus/Pro (Codex Subscription)"),
    ("xai", "xAI (Grok)"),
];

const BUILT_IN_PROVIDER_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("anthropic", "Anthropic"),
    ("amazon-bedrock", "Amazon Bedrock"),
    ("azure-openai-responses", "Azure OpenAI Responses"),
    ("cerebras", "Cerebras"),
    ("cloudflare-ai-gateway", "Cloudflare AI Gateway"),
    ("cloudflare-workers-ai", "Cloudflare Workers AI"),
    ("deepseek", "DeepSeek"),
    ("fireworks", "Fireworks"),
    ("google", "Google Gemini"),
    ("google-vertex", "Google Vertex AI"),
    ("groq", "Groq"),
    ("huggingface", "Hugging Face"),
    ("kimi-coding", "Kimi For Coding"),
    ("mistral", "Mistral"),
    ("minimax", "MiniMax"),
    ("minimax-cn", "MiniMax (China)"),
    ("moonshotai", "Moonshot AI"),
    ("moonshotai-cn", "Moonshot AI (China)"),
    ("opencode", "OpenCode Zen"),
    ("opencode-go", "OpenCode Go"),
    ("openai", "OpenAI"),
    ("openrouter", "OpenRouter"),
    ("prime-agent-traces", "Prime Agent Traces"),
    ("prime-inference", "Prime Inference"),
    ("vercel-ai-gateway", "Vercel AI Gateway"),
    ("xai", "xAI (Grok)"),
    ("zai", "ZAI"),
    ("xiaomi", "Xiaomi MiMo"),
    ("xiaomi-token-plan-cn", "Xiaomi MiMo Token Plan (China)"),
    (
        "xiaomi-token-plan-ams",
        "Xiaomi MiMo Token Plan (Amsterdam)",
    ),
    (
        "xiaomi-token-plan-sgp",
        "Xiaomi MiMo Token Plan (Singapore)",
    ),
];

const PRIME_INFERENCE_PROVIDER_ID: &str = "prime-inference";

fn display_name(provider_id: &str) -> String {
    BUILT_IN_PROVIDER_DISPLAY_NAMES
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map_or_else(|| provider_id.to_string(), |(_, name)| name.to_string())
}

fn is_api_key_login_provider(
    provider_id: &str,
    built_in_provider_ids: &std::collections::HashSet<String>,
) -> bool {
    if BUILT_IN_PROVIDER_DISPLAY_NAMES
        .iter()
        .any(|(id, _)| *id == provider_id)
    {
        return true;
    }
    !built_in_provider_ids.contains(provider_id)
}

fn status_indicator(
    credential: Option<&AuthCredential>,
    status: &AuthStatus,
    auth_type: AuthType,
) -> Option<AuthStatusIndicator> {
    if status.source == Some(AuthSource::Stale) {
        return Some(AuthStatusIndicator {
            style: AuthStatusStyle::Warning,
            label: status
                .label
                .clone()
                .unwrap_or_else(|| "expired".to_string()),
        });
    }
    if let Some(source) = status.source {
        if source != AuthSource::Stored {
            return match auth_type {
                AuthType::ApiKey => Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Success,
                    label: api_key_source_label(source, status.label.as_deref()),
                }),
                AuthType::Oauth => Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Muted,
                    label: "unconfigured".to_string(),
                }),
            };
        }
    }
    if let Some(credential) = credential {
        let credential_type = match credential {
            AuthCredential::ApiKey { .. } | AuthCredential::McpStaticToken { .. } => {
                AuthType::ApiKey
            }
            AuthCredential::Oauth { .. } => AuthType::Oauth,
        };
        return Some(if credential_type == auth_type {
            AuthStatusIndicator {
                style: AuthStatusStyle::Success,
                label: "configured".to_string(),
            }
        } else {
            AuthStatusIndicator {
                style: AuthStatusStyle::Warning,
                label: match credential_type {
                    AuthType::Oauth => "subscription configured".to_string(),
                    AuthType::ApiKey => "API key configured".to_string(),
                },
            }
        });
    }
    if auth_type != AuthType::ApiKey {
        return Some(AuthStatusIndicator {
            style: AuthStatusStyle::Muted,
            label: "unconfigured".to_string(),
        });
    }
    None
}

fn api_key_source_label(source: AuthSource, label: Option<&str>) -> String {
    match source {
        AuthSource::Environment => {
            format!("env: {}", label.unwrap_or("API key"))
        }
        AuthSource::PrimeCli => label.unwrap_or("Prime CLI").to_string(),
        AuthSource::Runtime => "runtime API key".to_string(),
        AuthSource::Fallback => "custom API key".to_string(),
        AuthSource::ModelsJsonKey => "key in models.json".to_string(),
        AuthSource::ModelsJsonCommand => "command in models.json".to_string(),
        AuthSource::Stored | AuthSource::Stale => "unconfigured".to_string(),
    }
}

fn ts_row_order(a: &ProviderRow, b: &ProviderRow) -> std::cmp::Ordering {
    if a.auth_type != b.auth_type {
        return if a.auth_type == AuthType::Oauth {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        };
    }
    a.name.cmp(&b.name)
}

const ANTHROPIC_SUBSCRIPTION_AUTH_WARNING: &str = "Anthropic subscription auth is active. Usage draws from your plan limits, but Prime Agent identifies as Claude Code and this may violate Anthropic's terms — your account can be restricted or banned. An Anthropic API key avoids the risk. Manage usage at https://claude.ai/settings/usage.";

#[derive(Clone)]
pub struct ProviderAuth {
    cwd: PathBuf,
    agent_dir: PathBuf,
}

impl ProviderAuth {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        ProviderAuth {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
        }
    }

    fn auth_storage(&self) -> pa_core::auth::AuthStorage {
        pa_core::auth::AuthStorage::create(&self.agent_dir)
    }

    fn credential_status(&self, provider_id: &str) -> (Option<AuthCredential>, AuthStatus) {
        let auth = self.auth_storage();
        let credential = auth.get_all().credential(provider_id);
        let status = auth.get_auth_status(provider_id);
        (credential, status)
    }

    fn anthropic_subscription_warning_blocking(&self) -> Option<&'static str> {
        let mut auth = self.auth_storage();
        if let Some(credential) = auth.get_all().credential("anthropic") {
            if matches!(credential, AuthCredential::Oauth { .. }) {
                return Some(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING);
            }
        }
        auth.get_api_key("anthropic")
            .is_some_and(|key| key.starts_with("sk-ant-oat"))
            .then_some(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING)
    }
}

impl ProviderAuthCommands for ProviderAuth {
    fn login_options(&self) -> ProviderRowsFuture {
        let provider = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || provider.login_rows_blocking())
                .await
                .expect("the row build task ran")
        })
    }

    fn logout_options(&self) -> ProviderRowsFuture {
        let provider = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || provider.logout_rows_blocking())
                .await
                .expect("the row build task ran")
        })
    }

    fn login(&self, provider: &ProviderRow, api_key: Option<&str>) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let agent_dir = self.agent_dir.clone();
        let api_key = api_key.map(str::to_string);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || login_blocking(&provider_row, &agent_dir, api_key))
                .await
                .expect("the login task ran")
        })
    }

    fn login_on_panel(
        &self,
        provider: &ProviderRow,
        panel: pa_tui::auth_panel::AuthPanelHandle,
    ) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let cwd = self.cwd.clone();
        let agent_dir = self.agent_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                login_blocking_on_panel(&provider_row, cwd, agent_dir, panel)
            })
            .await
            .expect("the login task ran")
        })
    }

    fn anthropic_subscription_warning(&self) -> ProviderWarningFuture {
        let provider = self.clone();
        Box::pin(async move {
            let lookup = tokio::task::spawn_blocking(move || {
                provider.anthropic_subscription_warning_blocking()
            });
            match tokio::time::timeout(std::time::Duration::from_secs(10), lookup).await {
                Ok(joined) => joined.unwrap_or(None),
                Err(_) => None,
            }
        })
    }

    fn logout(&self, provider: &ProviderRow) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let agent_dir = self.agent_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || logout_blocking(&provider_row, &agent_dir))
                .await
                .expect("the logout task ran")
        })
    }
}

impl ProviderAuth {
    fn login_rows_blocking(self) -> Vec<ProviderRow> {
        let provider = self;
        {
            let mut rows: Vec<ProviderRow> = Vec::new();

            for (id, name) in SUBSCRIPTION_PROVIDERS {
                let (credential, status) = provider.credential_status(id);
                rows.push(ProviderRow {
                    id: id.to_string(),
                    name: name.to_string(),
                    auth_type: AuthType::Oauth,
                    status: status_indicator(credential.as_ref(), &status, AuthType::Oauth),
                    flow: AuthFlow::TerminalFlow,
                    configured: status.configured,
                    available: true,
                });
            }

            let registry = ModelRegistry::create(
                provider.auth_storage(),
                provider.agent_dir.join("models.json"),
            );
            let built_in_provider_ids: std::collections::HashSet<String> =
                pa_ai::models_generated::get_providers()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
            let mut providers: Vec<String> = registry
                .get_all()
                .iter()
                .map(|model| model.provider.clone())
                .collect();
            providers.sort();
            providers.dedup();
            for provider_id in providers {
                if !is_api_key_login_provider(&provider_id, &built_in_provider_ids) {
                    continue;
                }
                let (credential, status) = provider.credential_status(&provider_id);
                let flow = if provider_id == PRIME_INFERENCE_PROVIDER_ID {
                    AuthFlow::TerminalFlow
                } else {
                    AuthFlow::ApiKeyPrompt
                };
                rows.push(ProviderRow {
                    status: status_indicator(credential.as_ref(), &status, AuthType::ApiKey),
                    id: provider_id.clone(),
                    name: display_name(&provider_id),
                    auth_type: AuthType::ApiKey,
                    flow,
                    configured: status.configured,
                    available: true,
                });
            }

            rows.sort_by(|a, b| {
                let configured = |row: &ProviderRow| {
                    matches!(
                        row.status.as_ref().map(|status| status.style),
                        Some(AuthStatusStyle::Success)
                    )
                };
                configured(b).cmp(&configured(a)).then(ts_row_order(a, b))
            });
            let mut sorted: Vec<ProviderRow> = Vec::with_capacity(rows.len());
            let mut rest = rows;
            if let Some(index) = rest
                .iter()
                .position(|row| row.id == PRIME_INFERENCE_PROVIDER_ID)
            {
                sorted.push(rest.remove(index));
            }
            sorted.append(&mut rest);
            sorted
        }
    }

    fn logout_rows_blocking(self) -> Vec<ProviderRow> {
        let auth = self.auth_storage();
        let mut rows: Vec<ProviderRow> = Vec::new();
        for provider_id in auth.list() {
            let Some(credential) = auth.get_all().credential(&provider_id) else {
                continue;
            };
            let auth_type = match credential {
                AuthCredential::ApiKey { .. } | AuthCredential::McpStaticToken { .. } => {
                    AuthType::ApiKey
                }
                AuthCredential::Oauth { .. } => AuthType::Oauth,
            };
            let api_key_label = pa_core::mcp::API_KEY_CREDENTIALS
                .iter()
                .find(|(id, _)| *id == provider_id)
                .map(|(_, label)| *label);
            let name = if let Some(label) = api_key_label {
                label.to_string()
            } else if provider_id.starts_with("mcp:") {
                provider_id
                    .strip_prefix("mcp:")
                    .unwrap_or(&provider_id)
                    .to_string()
            } else {
                display_name(&provider_id)
            };
            rows.push(ProviderRow {
                id: provider_id,
                name,
                auth_type,
                status: Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Success,
                    label: "configured".to_string(),
                }),
                flow: AuthFlow::TerminalFlow,
                configured: true,
                available: true,
            });
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }
}

fn login_blocking(
    provider_row: &ProviderRow,
    agent_dir: &Path,
    api_key: Option<String>,
) -> ProviderAuthOutcome {
    if provider_row.auth_type == AuthType::Oauth {
        return ProviderAuthOutcome::Cancelled;
    }
    let Some(api_key) = api_key.filter(|key| !key.is_empty()) else {
        return ProviderAuthOutcome::Error(format!(
            "Failed to save API key for {}: API key cannot be empty.",
            provider_row.name
        ));
    };
    let mut auth = pa_core::auth::AuthStorage::create(agent_dir);
    auth.set(
        &provider_row.id,
        AuthCredential::ApiKey {
            key: api_key,
            prime_team: None,
        },
    );
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!("could not save the API key: {error}"));
    }
    ProviderAuthOutcome::Status(format!(
        "Saved API key for {}. Credentials saved to {}",
        provider_row.name,
        agent_dir.join("auth.json").display()
    ))
}

fn login_blocking_on_panel(
    provider_row: &ProviderRow,
    cwd: PathBuf,
    agent_dir: PathBuf,
    panel: pa_tui::auth_panel::AuthPanelHandle,
) -> ProviderAuthOutcome {
    if let Some(server) = provider_row.id.strip_prefix("mcp:") {
        let auth = crate::mcp_login::TerminalMcpAuth::new(cwd, agent_dir);
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error: std::io::Error| format!("login failed: {error}"),
                |runtime| {
                    runtime.block_on(pa_tui::client_auth::run_mcp_auth_command(
                        &auth,
                        &format!("login {server}"),
                        panel,
                    ))
                },
            );
        return if outcome.starts_with("Usage:") {
            ProviderAuthOutcome::Error(outcome)
        } else {
            ProviderAuthOutcome::Status(outcome)
        };
    }
    if provider_row.id == PRIME_INFERENCE_PROVIDER_ID {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error| {
                    ProviderAuthOutcome::Error(format!(
                        "Failed to login to {}: {error}",
                        provider_row.name
                    ))
                },
                |runtime| {
                    runtime.block_on(crate::prime_inference_login::run_prime_inference_login(
                        crate::prime_inference_login::PrimeLoginInputs {
                            agent_dir: &agent_dir,
                            provider_name: &provider_row.name,
                            config: &pa_core::auth::resolve_prime_inference_auth_config(),
                            http: &pa_core::auth::ReqwestPrimeHttp,
                            prime_cli_config_path:
                                crate::prime_inference_login::prime_cli_config_path(&agent_dir)
                                    .as_deref(),
                            prime_team_id: std::env::var("PRIME_TEAM_ID").ok().as_deref(),
                            poll_interval_ms: None,
                        },
                        &crate::prime_inference_login::PanelPrimeLoginUi::new(panel),
                    ))
                },
            );
    }
    if provider_row.id == pa_core::auth::OPENAI_CODEX_PROVIDER_ID {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error: std::io::Error| {
                    ProviderAuthOutcome::Error(format!(
                        "Failed to login to {}: {error}",
                        provider_row.name
                    ))
                },
                |runtime| {
                    runtime.block_on(
                        crate::codex_subscription_login::run_codex_subscription_login(
                            &agent_dir,
                            &provider_row.name,
                            &pa_ai::oauth::ReqwestCodexHttp::new(),
                            &crate::codex_subscription_login::PanelCodexLoginUi::new(panel),
                        ),
                    )
                },
            );
    }
    if provider_row.id == pa_core::auth::ANTHROPIC_PROVIDER_ID {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error: std::io::Error| {
                    ProviderAuthOutcome::Error(format!(
                        "Failed to login to {}: {error}",
                        provider_row.name
                    ))
                },
                |runtime| {
                    runtime.block_on(crate::subscription_login::run_anthropic_login(
                        &agent_dir,
                        &provider_row.name,
                        &pa_ai::oauth::ReqwestProviderHttp::new(),
                        &crate::subscription_login::PanelSubscriptionLoginUi::new(
                            panel,
                            &provider_row.id,
                        ),
                    ))
                },
            );
    }
    if provider_row.id == pa_core::auth::GITHUB_COPILOT_PROVIDER_ID {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error: std::io::Error| {
                    ProviderAuthOutcome::Error(format!(
                        "Failed to login to {}: {error}",
                        provider_row.name
                    ))
                },
                |runtime| {
                    runtime.block_on(crate::subscription_login::run_github_copilot_login(
                        &agent_dir,
                        &provider_row.name,
                        &pa_ai::oauth::ReqwestProviderHttp::new(),
                        &crate::subscription_login::PanelSubscriptionLoginUi::new(
                            panel,
                            &provider_row.id,
                        ),
                    ))
                },
            );
    }
    if provider_row.id == pa_core::auth::XAI_PROVIDER_ID {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |error: std::io::Error| {
                    ProviderAuthOutcome::Error(format!(
                        "Failed to login to {}: {error}",
                        provider_row.name
                    ))
                },
                |runtime| {
                    runtime.block_on(crate::subscription_login::run_xai_login(
                        &agent_dir,
                        &provider_row.name,
                        &pa_ai::oauth::ReqwestProviderHttp::new(),
                        &crate::subscription_login::PanelSubscriptionLoginUi::new(
                            panel,
                            &provider_row.id,
                        ),
                    ))
                },
            );
    }
    ProviderAuthOutcome::Cancelled
}

fn logout_blocking(provider_row: &ProviderRow, agent_dir: &Path) -> ProviderAuthOutcome {
    let mut auth = pa_core::auth::AuthStorage::create(agent_dir);
    if auth.get_all().get(&provider_row.id).is_none() {
        return ProviderAuthOutcome::Status(format!("{} is not configured.", provider_row.name));
    }
    auth.logout(&provider_row.id);
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!("Logout failed: {error}"));
    }
    if let Some(server) = provider_row.id.strip_prefix("mcp:") {
        if let Err(error) =
            crate::mcp_login::cli_mcp_manager(agent_dir, agent_dir).remove_connection_record(server)
        {
            return ProviderAuthOutcome::Error(format!(
                "Credentials were removed, but removing the MCP connection record failed: {error}"
            ));
        }
    }
    match provider_row.auth_type {
        AuthType::Oauth => ProviderAuthOutcome::Status(format!(
            "Logged out of {}",
            provider_row.name
        )),
        AuthType::ApiKey => ProviderAuthOutcome::Status(format!(
            "Removed stored API key for {}. Environment variables and models.json config are unchanged.",
            provider_row.name
        )),
    }
}

#[cfg(test)]
mod tests;
