//! Auth credential types.

use serde::{Deserialize, Serialize};

pub const PRIME_INFERENCE_PROVIDER_ID: &str = "prime-inference";

/// The Serper web-search credential's auth-store slot (auth.json's `serper`
/// key, the `AuthCredential::ApiKey` form): the websearch skill's runtime
/// reads it on every call, and the `/mcp` view's api-key entry stores it.
pub const SERPER_CREDENTIAL_ID: &str = "serper";

/// The credential's display name (the `/mcp` row and the logout row).
pub const SERPER_CREDENTIAL_NAME: &str = "Serper (web search)";

/// The You.com Eco web-search credential's auth-store slot (the same form).
pub const ECO_CREDENTIAL_ID: &str = "eco";

/// The Eco credential's display name (the `/mcp` row and the logout row).
pub const ECO_CREDENTIAL_NAME: &str = "You.com Eco (web search)";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrimeTeamCredential {
    pub team_id: String,
    pub name: String,
    pub slug: Option<String>,
    pub role: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PrimeTeamAssignment {
    PreserveWhenKeyMatches,
    PersonalAccount,
    Team(PrimeTeamCredential),
}

#[derive(Debug, Clone, PartialEq)]
pub enum StoredPrimeTeam {
    NotSelected,
    PersonalAccount,
    Team(PrimeTeamCredential),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthCredential {
    #[serde(rename = "api_key")]
    ApiKey {
        key: String,
        #[serde(rename = "primeTeam", default, skip_serializing_if = "Option::is_none")]
        prime_team: Option<PrimeTeamCredential>,
    },
    #[serde(rename = "mcp_static_token")]
    McpStaticToken {
        bearer: String,
        #[serde(rename = "endpoint", default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
    },
    #[serde(rename = "oauth")]
    Oauth {
        access: String,
        refresh: Option<String>,
        expires: i64,
        #[serde(rename = "accountId", default, skip_serializing_if = "Option::is_none")]
        account_id: Option<String>,
        #[serde(
            rename = "enterpriseUrl",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        enterprise_url: Option<String>,
        #[serde(rename = "endpoint", default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(
            rename = "tokenEndpoint",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        token_endpoint: Option<String>,
        #[serde(rename = "clientId", default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(rename = "resource", default, skip_serializing_if = "Option::is_none")]
        resource: Option<String>,
        #[serde(rename = "issuer", default, skip_serializing_if = "Option::is_none")]
        issuer: Option<String>,
        #[serde(
            rename = "audienceMode",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        audience_mode: Option<String>,
    },
}

impl AuthCredential {
    #[must_use]
    pub fn credential_type(&self) -> &'static str {
        match self {
            AuthCredential::ApiKey { .. } => "api_key",
            AuthCredential::McpStaticToken { .. } => "mcp_static_token",
            AuthCredential::Oauth { .. } => "oauth",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthStorageData(pub serde_json::Map<String, serde_json::Value>);

impl AuthStorageData {
    #[must_use]
    pub fn get(&self, provider: &str) -> Option<&serde_json::Value> {
        self.0.get(provider)
    }

    #[must_use]
    pub fn credential(&self, provider: &str) -> Option<AuthCredential> {
        self.0
            .get(provider)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    pub fn insert(&mut self, provider: &str, credential: &AuthCredential) {
        if let Ok(value) = serde_json::to_value(credential) {
            self.0.insert(provider.to_string(), value);
        }
    }

    pub fn remove(&mut self, provider: &str) {
        self.0.remove(provider);
    }

    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthSource {
    Stored,
    Runtime,
    Environment,
    PrimeCli,
    Fallback,
    ModelsJsonKey,
    ModelsJsonCommand,
    Stale,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    pub configured: bool,
    pub source: Option<AuthSource>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthSourceToken {
    pub provider: String,
    pub source: AuthSource,
    pub identity_fingerprint: String,
    pub value_fingerprint: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_wire_shapes() {
        let api_key: AuthCredential =
            serde_json::from_value(serde_json::json!({ "type": "api_key", "key": "sk" })).unwrap();
        assert!(matches!(api_key, AuthCredential::ApiKey { .. }));
        let oauth: AuthCredential = serde_json::from_value(
            serde_json::json!({ "type": "oauth", "access": "a", "refresh": "r", "expires": 123 }),
        )
        .unwrap();
        assert!(matches!(oauth, AuthCredential::Oauth { .. }));
        let codex: AuthCredential = serde_json::from_value(serde_json::json!({
            "type": "oauth", "access": "a", "refresh": "r", "expires": 123,
            "accountId": "acct-1"
        }))
        .unwrap();
        assert!(matches!(
            &codex,
            AuthCredential::Oauth { account_id: Some(account_id), .. } if account_id == "acct-1"
        ));
        let emitted = serde_json::to_value(&codex).unwrap();
        assert_eq!(emitted["accountId"], "acct-1");
    }
}
