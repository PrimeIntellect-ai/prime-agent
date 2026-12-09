use serde_json::Value;

use crate::theme::ThemeColor;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct McpServiceRow {
    pub service_id: String,
    pub label: String,
    pub connection_status: String,
    pub connectable: bool,
    pub login_pending: bool,
    pub uses_oauth: bool,
    pub source: String,
    pub connection_ids: Vec<String>,
    pub paste_token: bool,
    pub aliases: Vec<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub publisher: Option<String>,
    pub docs_url: Option<String>,
    pub setup_hint: Option<String>,
    pub tool_count: Option<usize>,
    pub verified_at: Option<u64>,
}

impl McpServiceRow {
    pub(super) fn from_roster_entry(value: &Value) -> Option<Self> {
        let connected = value
            .get("connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(McpServiceRow {
            service_id: value.get("server")?.as_str()?.to_string(),
            label: value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            connection_status: if connected {
                "connected"
            } else {
                "not_connected"
            }
            .to_string(),
            connectable: !connected,
            login_pending: false,
            uses_oauth: value
                .get("usesOAuth")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            source: "catalog".to_string(),
            connection_ids: Vec::new(),
            paste_token: false,
            aliases: Vec::new(),
            description: None,
            category: None,
            publisher: None,
            docs_url: None,
            setup_hint: None,
            tool_count: None,
            verified_at: None,
        })
    }

    pub(super) fn from_value(value: &Value) -> Option<Self> {
        let connection_ids = value
            .get("connectionIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Some(McpServiceRow {
            service_id: value.get("serviceId")?.as_str()?.to_string(),
            label: value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            connection_status: value
                .get("connectionStatus")
                .and_then(Value::as_str)
                .unwrap_or("not_connected")
                .to_string(),
            connectable: value
                .get("connectable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            login_pending: value
                .get("loginPending")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            uses_oauth: value
                .get("usesOAuth")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            source: value
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("catalog")
                .to_string(),
            connection_ids,
            paste_token: value
                .get("pasteToken")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            aliases: value
                .get("aliases")
                .and_then(Value::as_array)
                .map(|aliases| {
                    aliases
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            description: value
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
            category: value
                .get("category")
                .and_then(Value::as_str)
                .map(str::to_string),
            publisher: value
                .get("publisher")
                .and_then(Value::as_str)
                .map(str::to_string),
            docs_url: value
                .get("docsUrl")
                .and_then(Value::as_str)
                .map(str::to_string),
            setup_hint: value
                .get("setupHint")
                .and_then(Value::as_str)
                .map(str::to_string),
            tool_count: value
                .get("toolCount")
                .and_then(Value::as_u64)
                .map(|c| c as usize),
            verified_at: value.get("verifiedAt").and_then(Value::as_u64),
        })
    }

    fn status_text(&self) -> (ThemeColor, String) {
        if self.login_pending {
            return (ThemeColor::Warning, "Login in progress".to_string());
        }
        match self.connection_status.as_str() {
            "connected" => (
                ThemeColor::Success,
                match self.tool_count {
                    Some(tool_count) => format!("Connected \u{b7} {tool_count} tools"),
                    None => "Connected".to_string(),
                },
            ),
            "pending" => (ThemeColor::Warning, "Needs verification".to_string()),
            "error" => (
                ThemeColor::Error,
                if self.connectable {
                    "Reconnect"
                } else {
                    "Needs attention"
                }
                .to_string(),
            ),
            "setup_required" => (ThemeColor::Warning, "Requires setup".to_string()),
            "disabled" => (ThemeColor::Muted, "Disabled".to_string()),
            _ => (
                if self.connectable {
                    ThemeColor::Text
                } else {
                    ThemeColor::Muted
                },
                if self.connectable {
                    "Connect"
                } else {
                    "Not connected"
                }
                .to_string(),
            ),
        }
    }

    pub(super) fn detail_text(&self) -> Option<String> {
        if self.connection_status == "setup_required" || self.connection_status == "error" {
            self.setup_hint.clone().or_else(|| self.description.clone())
        } else {
            self.description.clone().or_else(|| self.setup_hint.clone())
        }
    }

    pub(super) fn target(&self) -> &str {
        self.service_id.as_str()
    }

    pub(super) fn wants_paste(&self) -> bool {
        self.paste_token && self.connection_ids.is_empty()
    }

    fn action_text(&self) -> &'static str {
        if self.paste_token && self.connection_ids.is_empty() {
            return "paste token";
        }
        if !self.connection_ids.is_empty() {
            return "manage accounts";
        }
        if self.source == "user" && !self.uses_oauth {
            return "manage";
        }
        match self.connection_status.as_str() {
            "connected" => "re-verify",
            "pending" => "verify",
            _ if !self.connectable => "setup guidance",
            "error" => "reconnect",
            _ => "connect",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct McpCredentialRow {
    pub(super) id: String,
    pub(super) label: String,
    configured: bool,
}

impl McpCredentialRow {
    pub(super) fn from_value(value: &Value) -> Option<Self> {
        Some(McpCredentialRow {
            id: value.get("id")?.as_str()?.to_string(),
            label: value
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            configured: value
                .get("configured")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    fn status_text(&self) -> (ThemeColor, String) {
        if self.configured {
            (ThemeColor::Success, "Configured".to_string())
        } else {
            (ThemeColor::Muted, "Not configured".to_string())
        }
    }

    fn action_text(&self) -> &'static str {
        if self.configured {
            "replace key"
        } else {
            "add key"
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub(super) enum McpRow {
    Service(McpServiceRow),
    Credential(McpCredentialRow),
}

impl McpRow {
    pub(super) fn primary_line(&self) -> String {
        flatten_to_single_line(match self {
            McpRow::Service(service) => &service.label,
            McpRow::Credential(credential) => &credential.label,
        })
    }

    pub(super) fn target(&self) -> &str {
        match self {
            McpRow::Service(service) => service.service_id.as_str(),
            McpRow::Credential(credential) => credential.id.as_str(),
        }
    }

    pub(super) fn status_text(&self) -> (ThemeColor, String) {
        match self {
            McpRow::Service(service) => service.status_text(),
            McpRow::Credential(credential) => credential.status_text(),
        }
    }

    pub(super) fn detail_text(&self) -> Option<String> {
        match self {
            McpRow::Service(service) => service.detail_text(),
            McpRow::Credential(_) => None,
        }
    }

    pub(super) fn action_text(&self) -> &'static str {
        match self {
            McpRow::Service(service) => service.action_text(),
            McpRow::Credential(credential) => credential.action_text(),
        }
    }

    pub(super) fn identity_fields(&self) -> Vec<&str> {
        match self {
            McpRow::Service(service) => {
                let mut fields = vec![service.label.as_str(), service.service_id.as_str()];
                fields.extend(service.aliases.iter().map(String::as_str));
                fields
            }
            McpRow::Credential(credential) => {
                vec![credential.label.as_str(), credential.id.as_str()]
            }
        }
    }

    pub(super) fn description_fields(&self) -> Vec<&str> {
        match self {
            McpRow::Service(service) => service
                .description
                .iter()
                .chain(service.setup_hint.iter())
                .map(String::as_str)
                .collect(),
            McpRow::Credential(_) => Vec::new(),
        }
    }
}

pub(super) fn flatten_to_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
