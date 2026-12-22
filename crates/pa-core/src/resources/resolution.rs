//! Resource resolution wiring: the package manager resolves configured
//! packages, settings arrays, auto-discovery, and bundled skills; the loader
//! consumes the enabled paths (skills and prompts join the session). Theme
//! loading is a downstream seam.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::resources::ResourceLoaderOptions;
use crate::settings::SettingsManager;

use crate::packages::PathMetadata;
use crate::packages::{
    MetadataSource, PackageManager, PackageManagerOptions, ResolvedPaths, ResolvedResource,
};
use crate::skills::{
    SourceInfo as SkillSourceInfo, SourceOrigin as SkillSourceOrigin,
    SourceScope as SkillSourceScope,
};

/// Session-facing provenance for resolved paths, keyed by resolved path
/// (ordered: first entry wins, matching the TS metadata map).
pub(crate) type SourceInfoIndex = Vec<(String, SkillSourceInfo)>;

fn metadata_source_info(metadata: &PathMetadata, path: &Path) -> SkillSourceInfo {
    SkillSourceInfo {
        path: path.display().to_string(),
        source: metadata.source.source_label(),
        scope: match metadata.scope {
            crate::packages::SourceScope::User => SkillSourceScope::User,
            crate::packages::SourceScope::Project => SkillSourceScope::Project,
            crate::packages::SourceScope::Temporary => SkillSourceScope::Temporary,
        },
        origin: match metadata.origin {
            crate::packages::ResourceOrigin::Package => SkillSourceOrigin::Package,
            crate::packages::ResourceOrigin::TopLevel => SkillSourceOrigin::TopLevel,
        },
        base_dir: metadata
            .base_dir
            .as_ref()
            .map(|dir| dir.display().to_string()),
    }
}

/// Record provenance for every resolved resource path (first wins).
pub(crate) fn index_source_infos(index: &mut SourceInfoIndex, resources: &[ResolvedResource]) {
    for resource in resources {
        let key = resource.path.display().to_string();
        if !index.iter().any(|(existing, _)| existing == &key) {
            index.push((
                key,
                metadata_source_info(&resource.metadata, &resource.path),
            ));
        }
    }
}

/// The resolved-path provenance of a loaded file: exact match, else the
/// nearest parent entry (a resource directory owns the files under it).
pub(crate) fn find_source_info(
    index: &SourceInfoIndex,
    file_path: &Path,
) -> Option<SkillSourceInfo> {
    let normalized = file_path.display().to_string();
    let canonical_target = crate::skills::loader::canonicalize_path(file_path);
    for (key, info) in index {
        let key_path = Path::new(key);
        if key_path == file_path
            || crate::skills::loader::canonicalize_path(key_path) == canonical_target
        {
            return Some(SkillSourceInfo {
                path: normalized,
                ..info.clone()
            });
        }
    }
    for (key, info) in index {
        let key_path = Path::new(key);
        if file_path.starts_with(key_path)
            || canonical_target.starts_with(crate::skills::loader::canonicalize_path(key_path))
        {
            return Some(SkillSourceInfo {
                path: normalized,
                ..info.clone()
            });
        }
    }
    None
}

fn index_additional_paths(index: &mut SourceInfoIndex, paths: &[PathBuf]) {
    for path in paths {
        let key = path.display().to_string();
        let canonical = crate::skills::loader::canonicalize_path(path);
        let already_indexed = index.iter().any(|(existing, _)| {
            let existing_path = Path::new(existing);
            existing_path == path
                || crate::skills::loader::canonicalize_path(existing_path) == canonical
        });
        if !already_indexed {
            index.push((
                key.clone(),
                SkillSourceInfo {
                    path: key,
                    source: "cli".to_string(),
                    scope: SkillSourceScope::Temporary,
                    origin: SkillSourceOrigin::TopLevel,
                    base_dir: None,
                },
            ));
        }
    }
}

/// Auto-discovered and package skill resources that point at a directory
/// resolve to its `SKILL.md` when present.
fn map_skill_path(resource: &ResolvedResource) -> PathBuf {
    let is_mappable = resource.metadata.source == MetadataSource::Auto
        || resource.metadata.origin == crate::packages::ResourceOrigin::Package;
    if !is_mappable {
        return resource.path.clone();
    }
    let Ok(meta) = std::fs::metadata(&resource.path) else {
        return resource.path.clone();
    };
    if !meta.is_dir() {
        return resource.path.clone();
    }
    let skill_file = resource.path.join("SKILL.md");
    if skill_file.exists() {
        return skill_file;
    }
    resource.path.clone()
}

pub(crate) fn enabled_paths(resources: &[ResolvedResource]) -> Vec<PathBuf> {
    resources
        .iter()
        .filter(|resource| resource.enabled())
        .map(|resource| resource.path.clone())
        .collect()
}

/// Deduplicate by canonicalized path, preserving first-seen order without re-trimming.
fn merge_resolved_paths(groups: &[&[PathBuf]]) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for path in groups.iter().flat_map(|group| group.iter()) {
        let canonical = crate::skills::loader::canonicalize_path(path);
        if seen.insert(canonical) {
            merged.push(path.display().to_string());
        }
    }
    merged
}

/// Resolve a resource path: tilde expansion, then cwd-relative
/// absolutization.
fn resolve_resource_path(input: &str, cwd: &Path) -> PathBuf {
    let expanded = pa_types::platform::expand_tilde(input);
    if expanded.is_absolute() {
        return expanded;
    }
    cwd.join(expanded)
}

/// The full resolve step of resource loading: package-manager resolution,
/// returning the resolved paths, the enabled session paths (skills mapped
/// to `SKILL.md`), and the provenance index.
pub(crate) struct ResolutionOutput {
    pub resolved: ResolvedPaths,
    pub skill_paths: Vec<String>,
    pub prompt_paths: Vec<String>,
    pub source_infos: SourceInfoIndex,
}

pub(crate) fn resolve_session_resources(
    options: &ResourceLoaderOptions,
    settings: SettingsManager,
) -> Result<ResolutionOutput> {
    let mut manager = PackageManager::with_options(PackageManagerOptions {
        cwd: options.cwd.clone(),
        agent_dir: options.agent_dir.clone(),
        settings,
        bundled_skills_dir: options.bundled_skills_dir.clone(),
        extra_builtin_skill_overrides: options.extra_builtin_skill_overrides.clone(),
    });
    let resolved = manager.resolve()?;

    let mut source_infos: SourceInfoIndex = Vec::new();
    index_source_infos(&mut source_infos, &resolved.skills);
    index_source_infos(&mut source_infos, &resolved.prompts);
    index_source_infos(&mut source_infos, &resolved.themes);

    let additional_prompts: Vec<PathBuf> = options
        .additional_prompt_paths
        .iter()
        .map(|entry| resolve_resource_path(entry, &options.cwd))
        .collect();
    let additional_skills: Vec<PathBuf> = options
        .additional_skill_paths
        .iter()
        .map(|entry| resolve_resource_path(entry, &options.cwd))
        .collect();
    index_additional_paths(&mut source_infos, &additional_skills);
    index_additional_paths(&mut source_infos, &additional_prompts);

    let enabled_prompts = enabled_paths(&resolved.prompts);
    // Skill loading is first-wins by name, and bundled skills win every name
    // collision: they load ahead of every other source, explicit paths
    // included. The loser's collision diagnostic names the settings line
    // that disables the bundled skill.
    let (builtin_skills, other_skills): (Vec<&ResolvedResource>, Vec<&ResolvedResource>) = resolved
        .skills
        .iter()
        .filter(|resource| resource.enabled())
        .partition(|resource| resource.metadata.source == MetadataSource::Builtin);
    let skill_path_bufs = |resources: Vec<&ResolvedResource>| -> Vec<PathBuf> {
        resources.into_iter().map(map_skill_path).collect()
    };
    let builtin_skills = skill_path_bufs(builtin_skills);
    let other_skills = skill_path_bufs(other_skills);

    let prompt_paths = if options.no_prompt_templates {
        merge_resolved_paths(&[&additional_prompts])
    } else {
        merge_resolved_paths(&[&enabled_prompts, &additional_prompts])
    };

    let skill_paths = if options.no_skills {
        merge_resolved_paths(&[&additional_skills])
    } else {
        merge_resolved_paths(&[&builtin_skills, &additional_skills, &other_skills])
    };

    Ok(ResolutionOutput {
        resolved,
        skill_paths,
        prompt_paths,
        source_infos,
    })
}
