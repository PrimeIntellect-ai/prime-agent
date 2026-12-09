pub(crate) mod auto;
pub(crate) mod collect;
pub(crate) mod discovery;
pub(crate) mod manager;
pub(crate) mod patterns;

#[cfg(test)]
pub(crate) mod tests;

use std::path::PathBuf;

use super::SourceScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceType {
    Skills,
    Prompts,
    Themes,
}

pub(crate) const RESOURCE_TYPES: [ResourceType; 3] = [
    ResourceType::Skills,
    ResourceType::Prompts,
    ResourceType::Themes,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceOrigin {
    Package,
    TopLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetadataSource {
    Local,
    Auto,
    Builtin,
    Package(String),
}

impl MetadataSource {
    pub(crate) fn source_label(&self) -> String {
        match self {
            MetadataSource::Local => "local".to_string(),
            MetadataSource::Auto => "auto".to_string(),
            MetadataSource::Builtin => "builtin".to_string(),
            MetadataSource::Package(source) => source.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMetadata {
    pub source: MetadataSource,
    pub scope: SourceScope,
    pub origin: ResourceOrigin,
    pub base_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DisabledBy {
    Settings,
    WebSearchOff,
    McpLogin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedResource {
    pub path: PathBuf,
    pub disabled_by: Option<DisabledBy>,
    pub metadata: PathMetadata,
}

impl ResolvedResource {
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.disabled_by.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedPaths {
    pub skills: Vec<ResolvedResource>,
    pub prompts: Vec<ResolvedResource>,
    pub themes: Vec<ResolvedResource>,
    pub diagnostics: Vec<crate::skills::diagnostics::ResourceDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingSourceAction {
    Install,
    Skip,
    Error,
}

pub(crate) fn resource_precedence_rank(metadata: &PathMetadata) -> u8 {
    match metadata.source {
        MetadataSource::Builtin => 5,
        _ if metadata.origin == ResourceOrigin::Package => 4,
        _ => {
            let scope_base = u8::from(metadata.scope != SourceScope::Project) * 2;
            scope_base + u8::from(metadata.source != MetadataSource::Local)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PackageFilter {
    pub skills: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
}

impl PackageFilter {
    fn get(&self, resource_type: ResourceType) -> Option<&Vec<String>> {
        match resource_type {
            ResourceType::Skills => self.skills.as_ref(),
            ResourceType::Prompts => self.prompts.as_ref(),
            ResourceType::Themes => self.themes.as_ref(),
        }
    }
}

pub(crate) struct ConfiguredSource {
    pub source: String,
    pub scope: SourceScope,
    pub filter: Option<PackageFilter>,
}

#[derive(Debug, Default)]
pub(crate) struct PiManifest {
    pub skills: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
}

impl PiManifest {
    pub(crate) fn entries(&self, resource_type: ResourceType) -> Option<Vec<String>> {
        match resource_type {
            ResourceType::Skills => self.skills.clone(),
            ResourceType::Prompts => self.prompts.clone(),
            ResourceType::Themes => self.themes.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct ResourceMap {
    entries: Vec<(PathBuf, PathMetadata, Option<DisabledBy>)>,
    index: std::collections::HashMap<PathBuf, usize>,
}

impl ResourceMap {
    pub(crate) fn add(
        &mut self,
        path: &std::path::Path,
        metadata: PathMetadata,
        disabled_by: Option<DisabledBy>,
    ) {
        if path.as_os_str().is_empty() || self.index.contains_key(path) {
            return;
        }
        self.index.insert(path.to_path_buf(), self.entries.len());
        self.entries
            .push((path.to_path_buf(), metadata, disabled_by));
    }

    pub(crate) fn iter(
        &self,
    ) -> impl Iterator<Item = (&PathBuf, &PathMetadata, Option<DisabledBy>)> {
        self.entries
            .iter()
            .map(|(path, metadata, disabled_by)| (path, metadata, *disabled_by))
    }
}

#[derive(Default)]
pub(crate) struct ResourceAccumulator {
    pub skills: ResourceMap,
    pub prompts: ResourceMap,
    pub themes: ResourceMap,
    pub diagnostics: Vec<crate::skills::diagnostics::ResourceDiagnostic>,
}

impl ResourceAccumulator {
    pub(crate) fn map(&mut self, resource_type: ResourceType) -> &mut ResourceMap {
        match resource_type {
            ResourceType::Skills => &mut self.skills,
            ResourceType::Prompts => &mut self.prompts,
            ResourceType::Themes => &mut self.themes,
        }
    }
}

pub(crate) fn to_resolved_paths(accumulator: ResourceAccumulator) -> ResolvedPaths {
    let map_to_resolved = |map: ResourceMap| -> Vec<ResolvedResource> {
        let mut resolved: Vec<ResolvedResource> = map
            .iter()
            .map(|(path, metadata, disabled_by)| ResolvedResource {
                path: path.clone(),
                disabled_by,
                metadata: metadata.clone(),
            })
            .collect();
        resolved.sort_by_key(|resource| resource_precedence_rank(&resource.metadata));
        let mut seen = std::collections::HashSet::new();
        resolved
            .into_iter()
            .filter(|resource| {
                let canonical = crate::skills::loader::canonicalize_path(&resource.path);
                seen.insert(canonical)
            })
            .collect()
    };

    ResolvedPaths {
        skills: map_to_resolved(accumulator.skills),
        prompts: map_to_resolved(accumulator.prompts),
        themes: map_to_resolved(accumulator.themes),
        diagnostics: accumulator.diagnostics,
    }
}

pub(crate) fn settings_array(
    settings: &crate::settings::Settings,
    resource_type: ResourceType,
) -> Vec<String> {
    match resource_type {
        ResourceType::Skills => settings.skills.clone().unwrap_or_default(),
        ResourceType::Prompts => settings.prompts.clone().unwrap_or_default(),
        ResourceType::Themes => settings.themes.clone().unwrap_or_default(),
    }
}

pub(crate) fn resource_type_dir_name(resource_type: ResourceType) -> &'static str {
    match resource_type {
        ResourceType::Skills => "skills",
        ResourceType::Prompts => "prompts",
        ResourceType::Themes => "themes",
    }
}

pub(crate) fn top_level_metadata(source: MetadataSource, scope: SourceScope) -> PathMetadata {
    PathMetadata {
        source,
        scope,
        origin: ResourceOrigin::TopLevel,
        base_dir: None,
    }
}
