use std::collections::HashMap;
use std::path::PathBuf;

use super::catalog_schema::VerificationStatus;
use super::catalog_schema::{AuthStrategy, ClientRegistration, McpServiceEntry, SetupStatus};
use super::connection_store::McpConnectionRecord;
use super::local_catalog::load_local_service_catalog;

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct McpServiceDescriptor {
    pub service_id: String,
    pub label: String,
    pub aliases: Vec<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub publisher: Option<String>,
    pub brand: Option<String>,
    pub docs_url: Option<String>,
    pub homepage: Option<String>,
    pub transport: DescriptorTransport,
    pub auth_strategy: AuthStrategy,
    pub client_registration: Option<ClientRegistration>,
    pub reviewed_scopes: Vec<String>,
    pub setup: DescriptorSetup,
    pub metadata_reviewed: bool,
    pub legacy_builtin: bool,
    pub local_source: bool,
    pub pinned_from_record: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DescriptorTransport {
    Http { url: String },
    HttpTemplate,
    Sse { url: String },
    Stdio,
    Other,
}

impl DescriptorTransport {
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            DescriptorTransport::Http { url } | DescriptorTransport::Sse { url } => Some(url),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DescriptorSetup {
    pub status: SetupStatus,
    pub reason: Option<String>,
    pub fields: Vec<super::catalog_schema::McpSetupField>,
}

impl McpServiceDescriptor {
    pub fn from_entry(entry: &McpServiceEntry, local_source: bool) -> Self {
        let transport = match &entry.transport {
            super::catalog_schema::McpServiceTransport::Http { url } => {
                if entry.url.is_empty() {
                    DescriptorTransport::Other
                } else {
                    DescriptorTransport::Http { url: url.clone() }
                }
            }
            super::catalog_schema::McpServiceTransport::HttpTemplate { .. } => {
                DescriptorTransport::HttpTemplate
            }
            super::catalog_schema::McpServiceTransport::Sse { url } => {
                DescriptorTransport::Sse { url: url.clone() }
            }
            super::catalog_schema::McpServiceTransport::Stdio { .. } => DescriptorTransport::Stdio,
        };
        McpServiceDescriptor {
            service_id: entry.server.clone(),
            label: entry.label.clone(),
            aliases: entry.aliases.clone(),
            description: entry.description.clone(),
            category: entry.category.clone(),
            publisher: entry.publisher.clone(),
            brand: Some(entry.service.clone()).filter(|brand| brand != &entry.server),
            docs_url: entry.docs_url.clone(),
            homepage: entry.homepage.clone(),
            transport,
            auth_strategy: entry.auth.strategy,
            client_registration: Some(entry.auth.client_registration),
            reviewed_scopes: entry.auth.reviewed_scopes.clone().unwrap_or_default(),
            setup: DescriptorSetup {
                status: entry.setup.status,
                reason: entry.setup.reason.clone(),
                fields: entry.setup.fields.clone().unwrap_or_default(),
            },
            metadata_reviewed: entry.verification.status == VerificationStatus::MetadataReviewed,
            legacy_builtin: entry.legacy_builtin,
            local_source,
            pinned_from_record: false,
        }
    }

    pub fn pinned_from_record(record: &McpConnectionRecord) -> Self {
        McpServiceDescriptor {
            service_id: record.service_id.clone(),
            label: record.label.clone(),
            aliases: Vec::new(),
            description: None,
            category: None,
            publisher: None,
            brand: None,
            docs_url: None,
            homepage: None,
            transport: DescriptorTransport::Http {
                url: record.endpoint.clone(),
            },
            auth_strategy: AuthStrategy::Oauth,
            client_registration: Some(ClientRegistration::Unknown),
            reviewed_scopes: Vec::new(),
            setup: DescriptorSetup {
                status: SetupStatus::Ready,
                reason: None,
                fields: Vec::new(),
            },
            metadata_reviewed: false,
            legacy_builtin: false,
            local_source: false,
            pinned_from_record: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct McpCatalogResolution {
    pub descriptors: Vec<McpServiceDescriptor>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LocalCatalogSource {
    pub path: PathBuf,
    pub declared: bool,
}

pub const MAX_TOTAL_CATALOG_ENTRIES: usize = 500;

pub fn resolve_mcp_service_catalog(
    local_sources: &[LocalCatalogSource],
    remote: Option<&[super::catalog_schema::McpServiceEntry]>,
    records: &[McpConnectionRecord],
) -> McpCatalogResolution {
    let mut diagnostics: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, McpServiceDescriptor> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let add_entry = |entry: &McpServiceEntry,
                     local_source: bool,
                     by_id: &mut HashMap<String, McpServiceDescriptor>,
                     order: &mut Vec<String>,
                     diagnostics: &mut Vec<String>| {
        if by_id.contains_key(&entry.server) {
            diagnostics.push(format!(
                "Duplicate MCP service id \"{}\"; the first source wins.",
                entry.server
            ));
            return;
        }
        order.push(entry.server.clone());
        by_id.insert(
            entry.server.clone(),
            McpServiceDescriptor::from_entry(entry, local_source),
        );
    };

    let builtins = super::catalog_schema::compiled_builtin_services();
    let mut reserved: HashMap<String, String> = HashMap::new();
    for entry in &builtins {
        reserved.insert(entry.server.clone(), entry.label.clone());
        add_entry(entry, false, &mut by_id, &mut order, &mut diagnostics);
    }
    for source in local_sources {
        match load_local_service_catalog(&source.path, &reserved) {
            Ok(loaded) => {
                if loaded.path.is_none() {
                    if source.declared {
                        diagnostics.push(format!(
                            "Declared MCP catalog source not found: {}",
                            source.path.display()
                        ));
                    }
                    continue;
                }
                for entry in &loaded.entries {
                    add_entry(entry, true, &mut by_id, &mut order, &mut diagnostics);
                }
            }
            Err(reason) => {
                let reason = if reason.is_empty() {
                    "unknown error".to_string()
                } else {
                    reason.chars().take(200).collect()
                };
                diagnostics.push(format!(
                    "MCP catalog source failed to load: {}: {reason}",
                    source.path.display()
                ));
            }
        }
    }
    if let Some(remote_entries) = remote {
        for entry in remote_entries {
            add_entry(entry, false, &mut by_id, &mut order, &mut diagnostics);
        }
    }
    for record in records {
        if by_id.contains_key(&record.service_id) {
            continue;
        }
        if !order.contains(&record.service_id) {
            order.push(record.service_id.clone());
        }
        by_id.insert(
            record.service_id.clone(),
            McpServiceDescriptor::pinned_from_record(record),
        );
    }
    let mut descriptors: Vec<McpServiceDescriptor> = order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();
    if descriptors.len() > MAX_TOTAL_CATALOG_ENTRIES {
        let installed: std::collections::HashSet<&str> = records
            .iter()
            .map(|record| record.service_id.as_str())
            .collect();
        let mut kept: Vec<McpServiceDescriptor> = Vec::new();
        let mut fill: Vec<McpServiceDescriptor> = Vec::new();
        let mut ignored = 0usize;
        for descriptor in descriptors {
            let retained =
                installed.contains(descriptor.service_id.as_str()) || descriptor.legacy_builtin;
            if retained {
                kept.push(descriptor);
            } else if kept.len() + fill.len() < MAX_TOTAL_CATALOG_ENTRIES {
                fill.push(descriptor);
            } else {
                ignored += 1;
            }
        }
        diagnostics.push(format!(
            "MCP service catalog discovery capped at {MAX_TOTAL_CATALOG_ENTRIES} entries; {ignored} entries were ignored. Installed connections and built-in services are always kept{}.",
            if kept.len() > MAX_TOTAL_CATALOG_ENTRIES {
                format!(" (retained inventory alone exceeded the cap: {} kept)", kept.len())
            } else {
                String::new()
            }
        ));
        kept.extend(fill);
        descriptors = kept;
    }
    McpCatalogResolution {
        descriptors,
        diagnostics,
    }
}

pub fn default_local_catalog_source(agent_dir: &std::path::Path) -> LocalCatalogSource {
    LocalCatalogSource {
        path: agent_dir.join("mcp-services.json"),
        declared: false,
    }
}
