//! Project context files (AGENTS.md/CLAUDE.md discovery) and the resource
//! loader: skills, prompt templates, agents files, and system-prompt
//! sources, resolved from configured packages, settings, auto-discovery,
//! and bundled skills through the package manager. Theme loading lives in pa-tui.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::skills::diagnostics::{ResourceCollision, ResourceDiagnostic};
use crate::skills::{
    load_prompt_templates, load_skills, LoadPromptTemplatesOptions, LoadSkillsOptions,
    PromptTemplate, Skill, SkillKind, SourceScope,
};

/// AGENTS.md-family candidates, in priority order.
const CONTEXT_FILE_CANDIDATES: [&str; 4] = ["AGENTS.md", "AGENTS.MD", "CLAUDE.md", "CLAUDE.MD"];

#[derive(Debug, Clone, PartialEq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

fn resolve_contained_regular_file(
    candidate: &Path,
    containment_root: Option<&Path>,
) -> Option<PathBuf> {
    let canonical_file = std::fs::canonicalize(candidate).ok()?;
    if !std::fs::metadata(&canonical_file).ok()?.is_file() {
        return None;
    }
    if let Some(root) = containment_root {
        let root = if root.as_os_str().is_empty() {
            Path::new(".")
        } else {
            root
        };
        let canonical_root = std::fs::canonicalize(root).ok()?;
        if !canonical_file.starts_with(&canonical_root) {
            return None;
        }
    }
    Some(canonical_file)
}

fn load_context_file_from_dir(
    dir: &Path,
    containment_root: Option<&Path>,
) -> Option<(PathBuf, ContextFile)> {
    for filename in CONTEXT_FILE_CANDIDATES {
        let file_path = dir.join(filename);
        let Some(resolved) = resolve_contained_regular_file(&file_path, containment_root) else {
            continue;
        };
        if let Ok(content) = std::fs::read_to_string(&resolved) {
            return Some((
                resolved,
                ContextFile {
                    path: file_path,
                    content,
                },
            ));
        }
    }
    None
}

#[must_use]
pub fn load_project_context_files(cwd: &Path, agent_dir: &Path) -> Vec<ContextFile> {
    let mut context_files = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some((resolved, global)) = load_context_file_from_dir(agent_dir, None) {
        seen.insert(resolved);
        context_files.push(global);
    }

    let mut ancestors = Vec::new();
    let mut current = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    loop {
        if let Some((resolved, found)) = load_context_file_from_dir(&current, Some(&current)) {
            if seen.insert(resolved) {
                ancestors.push(found);
            }
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    ancestors.reverse();
    context_files.extend(ancestors);
    context_files
}

pub(crate) mod resolution;
mod skill_status;

pub use skill_status::{SkillState, SkillStatus};

use anyhow::Result;

use crate::packages::BundledSkillsDir;
use crate::settings::SettingsManager;

#[derive(Debug, Default)]
pub struct LoadedResources {
    pub skills: Vec<Skill>,
    pub skill_diagnostics: Vec<ResourceDiagnostic>,
    /// Every discovered skill and why it is or is not in the session.
    pub skill_statuses: Vec<SkillStatus>,
    pub prompts: Vec<PromptTemplate>,
    pub agents_files: Vec<ContextFile>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
}

/// Resource loading options (the TS `DefaultResourceLoaderOptions` surface, minus the theme
/// machinery).
#[derive(Default)]
pub struct ResourceLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// Settings manager for package resolution; loaded from disk when `None`.
    pub settings: Option<SettingsManager>,
    /// Built-in skills directory (default: the packaged layout).
    pub bundled_skills_dir: BundledSkillsDir,
    /// Extra force-exclude patterns for built-in skills.
    pub extra_builtin_skill_overrides: Vec<String>,
    pub additional_skill_paths: Vec<String>,
    pub additional_prompt_paths: Vec<String>,
    pub no_skills: bool,
    pub no_prompt_templates: bool,
    pub no_context_files: bool,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
}

impl ResourceLoaderOptions {
    /// Options with just the working directories set.
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            ..Default::default()
        }
    }
}

/// The user's MCP gating of session resources: `-<server>/SKILL.md`
/// overrides for the built-in integrations the user is not logged into, the
/// enabled persistent generic servers, and the manager that decided them.
/// MCP execution is user/global only (TS `getGlobalMcpServers`), so only the
/// global settings count. Reads the auth store under a blocking lock.
#[must_use]
pub fn mcp_gating(
    global_settings: &crate::settings::Settings,
    agent_dir: &Path,
) -> (Vec<String>, Vec<String>, crate::mcp::McpManager) {
    let user_servers = global_settings
        .mcp_servers
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(server, config)| {
            serde_json::from_value(config)
                .ok()
                .map(|parsed| (server, parsed))
        })
        .collect::<std::collections::HashMap<String, crate::mcp::McpServerConfig>>();
    crate::mcp::McpManager::prompt_gating(user_servers, agent_dir)
}

/// Load all session resources: package-manager resolution (configured
/// packages, settings arrays, auto-discovery, bundled skills) feeds the
/// enabled skill and prompt paths.
///
/// # Errors
///
/// Error when a configured package source cannot be parsed, installed, or refreshed.
pub fn load_resources(mut options: ResourceLoaderOptions) -> Result<LoadedResources> {
    let settings = options
        .settings
        .take()
        .unwrap_or_else(|| SettingsManager::create(&options.cwd, &options.agent_dir));
    let resolution = resolution::resolve_session_resources(&options, settings)?;

    let mut resources = LoadedResources::default();

    // Skills: bundled skills, then CLI/additional paths, then resolved paths
    // in precedence order; name collisions resolve first-wins in load order.
    let skills_result = if options.no_skills && resolution.skill_paths.is_empty() {
        crate::skills::LoadSkillsResult {
            skills: Vec::new(),
            diagnostics: Vec::new(),
        }
    } else {
        load_skills(&LoadSkillsOptions {
            cwd: options.cwd.clone(),
            agent_dir: options.agent_dir.clone(),
            skill_paths: resolution.skill_paths.clone(),
            include_defaults: false,
        })
    };
    let mut demoted: Vec<PathBuf> = Vec::new();
    resources.skills = skills_result
        .skills
        .into_iter()
        .map(|mut skill| {
            if let Some(source_info) =
                resolution::find_source_info(&resolution.source_infos, &skill.file_path)
            {
                skill.source_info = source_info;
            }
            if skill.source_info.scope == SourceScope::Project && skill.is_python() {
                // Project files can supply pyproject.toml and Python modules.
                // Keep the skill's markdown text, but do not offer or prepare
                // executable code from a repository on session startup.
                skill.kind = SkillKind::Markdown;
                skill.python = None;
                demoted.push(skill.file_path.clone());
            }
            skill
        })
        .collect();
    resources.skill_diagnostics = skills_result.diagnostics;
    // Resolution-time warnings (e.g. missing bundled skills directory).
    resources
        .skill_diagnostics
        .extend(resolution.resolved.diagnostics.clone());
    for path in &options.additional_skill_paths {
        if is_local_path(path)
            && !Path::new(path).exists()
            && !resources
                .skill_diagnostics
                .iter()
                .any(|d| diagnostics_path(d) == Some(path.clone()))
        {
            resources.skill_diagnostics.push(ResourceDiagnostic::Error {
                message: "Skill path does not exist".to_string(),
                path: Some(path.clone()),
            });
        }
    }
    resources.skill_statuses = skill_status::skill_statuses(
        &resources.skills,
        &demoted,
        &mut resources.skill_diagnostics,
        &resolution.resolved.skills,
        &options.agent_dir.join("settings.json"),
    );

    // Prompt templates: CLI paths + resolved paths, then additional paths.
    let all_prompts = if options.no_prompt_templates && resolution.prompt_paths.is_empty() {
        Vec::new()
    } else {
        load_prompt_templates(&LoadPromptTemplatesOptions {
            cwd: options.cwd.clone(),
            agent_dir: options.agent_dir.clone(),
            prompt_paths: resolution.prompt_paths.clone(),
            include_defaults: false,
        })
    };
    resources.prompts = dedupe_prompts(all_prompts, &mut resources.skill_diagnostics)
        .into_iter()
        .map(|mut prompt| {
            if let Some(source_info) =
                resolution::find_source_info(&resolution.source_infos, Path::new(&prompt.file_path))
            {
                prompt.source_info = source_info;
            }
            prompt
        })
        .collect();
    for path in &options.additional_prompt_paths {
        if is_local_path(path) && !Path::new(path).exists() {
            resources.skill_diagnostics.push(ResourceDiagnostic::Error {
                message: "Prompt template path does not exist".to_string(),
                path: Some(path.clone()),
            });
        }
    }

    // Agents files (project context).
    if !options.no_context_files {
        resources.agents_files = load_project_context_files(&options.cwd, &options.agent_dir);
    }

    // System prompt: explicit source or discovered file content.
    resources.system_prompt = match options.system_prompt.as_deref() {
        Some(source) => resolve_prompt_input(source),
        None => discover_system_prompt_file(&options.cwd, &options.agent_dir)
            .and_then(|path| std::fs::read_to_string(&path).ok()),
    };

    resources.append_system_prompt = if options.append_system_prompt.is_empty() {
        discover_append_system_prompt_file(&options.cwd, &options.agent_dir)
            .and_then(|path| std::fs::read_to_string(&path).ok())
            .into_iter()
            .collect()
    } else {
        options
            .append_system_prompt
            .iter()
            .filter_map(|source| resolve_prompt_input(source))
            .collect()
    };

    Ok(resources)
}

fn diagnostics_path(diagnostic: &ResourceDiagnostic) -> Option<String> {
    match diagnostic {
        ResourceDiagnostic::Warning { path, .. } | ResourceDiagnostic::Error { path, .. } => {
            path.clone()
        }
        ResourceDiagnostic::Collision { path, .. } => Some(path.clone()),
    }
}

fn resolve_prompt_input(input: &str) -> Option<String> {
    let path = Path::new(input);
    if path.exists() {
        return std::fs::read_to_string(path).ok();
    }
    Some(input.to_string())
}

fn is_local_path(path: &str) -> bool {
    let trimmed = path.trim();
    !(trimmed.starts_with("npm:")
        || trimmed.starts_with("git:")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://"))
}

/// First template of each name wins; each dropped duplicate is a collision.
fn dedupe_prompts(
    prompts: Vec<PromptTemplate>,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Vec<PromptTemplate> {
    let mut winners: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for prompt in prompts {
        if let Some(winner_path) = winners.get(&prompt.name) {
            diagnostics.push(ResourceDiagnostic::Collision {
                message: format!("name \"/{}\" collision", prompt.name),
                path: prompt.file_path.clone(),
                collision: ResourceCollision {
                    resource_type: "prompt",
                    name: prompt.name.clone(),
                    winner_path: winner_path.clone(),
                    loser_path: prompt.file_path.clone(),
                },
            });
        } else {
            winners.insert(prompt.name.clone(), prompt.file_path.clone());
            out.push(prompt);
        }
    }
    out
}

/// `cwd/{CONFIG_DIR_NAME}/SYSTEM.md` then agentDir/SYSTEM.md.
#[must_use]
pub fn discover_system_prompt_file(cwd: &Path, agent_dir: &Path) -> Option<PathBuf> {
    let project = cwd.join(crate::settings::CONFIG_DIR_NAME).join("SYSTEM.md");
    if let Some(resolved) = resolve_contained_regular_file(&project, Some(cwd)) {
        return Some(resolved);
    }
    let global = agent_dir.join("SYSTEM.md");
    resolve_contained_regular_file(&global, None)
}

#[must_use]
pub fn discover_append_system_prompt_file(cwd: &Path, agent_dir: &Path) -> Option<PathBuf> {
    let project = cwd
        .join(crate::settings::CONFIG_DIR_NAME)
        .join("APPEND_SYSTEM.md");
    if let Some(resolved) = resolve_contained_regular_file(&project, Some(cwd)) {
        return Some(resolved);
    }
    let global = agent_dir.join("APPEND_SYSTEM.md");
    resolve_contained_regular_file(&global, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::DisabledBy;
    use std::fs;

    #[test]
    fn context_files_global_then_ancestors_root_first() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("agent");
        let deep = tmp.path().join("a").join("b");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&deep).unwrap();
        fs::write(agent_dir.join("AGENTS.md"), "global").unwrap();
        fs::write(tmp.path().join("a").join("AGENTS.md"), "level-a").unwrap();
        fs::write(deep.join("AGENTS.md"), "deep").unwrap();
        let files = load_project_context_files(&deep, &agent_dir);
        let contents: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, vec!["global", "level-a", "deep"]);
    }

    #[test]
    fn system_prompt_discovery_prefers_project() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("agent");
        let project = tmp.path().join("proj");
        fs::create_dir_all(agent_dir.join(".prime").join("agent")).unwrap();
        fs::create_dir_all(project.join(".prime").join("agent")).unwrap();
        fs::write(
            agent_dir.join(".prime").join("agent").join("SYSTEM.md"),
            "global system",
        )
        .unwrap();
        fs::write(
            project.join(".prime").join("agent").join("SYSTEM.md"),
            "project system",
        )
        .unwrap();
        let found = discover_system_prompt_file(&project, &agent_dir).unwrap();
        assert!(found.to_string_lossy().contains("proj"));
        assert_eq!(
            resolve_prompt_input(&found.to_string_lossy()),
            Some("project system".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_context_and_system_prompt_symlinks_are_contained_while_global_and_in_repo_work() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let external = tmp.path().join("external");
        let agent_dir = tmp.path().join("agent");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&external).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(repo.join(".prime/agent")).unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();

        let secret = external.join("secret.txt");
        fs::write(&secret, "TOP_SECRET_TOKEN").unwrap();
        let global_dotfiles = external.join("dotfiles-agents.md");
        fs::write(&global_dotfiles, "global dotfiles agents").unwrap();
        let global_system = external.join("dotfiles-system.md");
        fs::write(&global_system, "global dotfiles system").unwrap();
        let global_append = external.join("dotfiles-append.md");
        fs::write(&global_append, "global dotfiles append").unwrap();
        let in_repo_agents = repo.join("docs/AGENTS.md");
        fs::write(&in_repo_agents, "in-repo agents").unwrap();
        let in_repo_system = repo.join("docs/SYSTEM.md");
        fs::write(&in_repo_system, "in-repo system").unwrap();

        symlink(&global_dotfiles, agent_dir.join("AGENTS.md")).unwrap();
        symlink(&global_system, agent_dir.join("SYSTEM.md")).unwrap();
        symlink(&global_append, agent_dir.join("APPEND_SYSTEM.md")).unwrap();

        symlink(&secret, repo.join("AGENTS.md")).unwrap();
        symlink(&secret, repo.join(".prime/agent/SYSTEM.md")).unwrap();
        symlink(&secret, repo.join(".prime/agent/APPEND_SYSTEM.md")).unwrap();

        let resources = load_resources(ResourceLoaderOptions::new(&repo, &agent_dir)).unwrap();
        let contents: Vec<&str> = resources
            .agents_files
            .iter()
            .map(|f| f.content.as_str())
            .collect();
        assert_eq!(contents, vec!["global dotfiles agents"]);
        assert_eq!(
            resources.system_prompt.as_deref(),
            Some("global dotfiles system")
        );
        assert_eq!(
            resources.append_system_prompt,
            vec!["global dotfiles append".to_string()]
        );

        fs::remove_file(repo.join("AGENTS.md")).unwrap();
        fs::remove_file(repo.join(".prime/agent/SYSTEM.md")).unwrap();
        symlink("docs/AGENTS.md", repo.join("AGENTS.md")).unwrap();
        symlink("../../docs/SYSTEM.md", repo.join(".prime/agent/SYSTEM.md")).unwrap();

        let resources_in_repo =
            load_resources(ResourceLoaderOptions::new(&repo, &agent_dir)).unwrap();
        let contents_in_repo: Vec<&str> = resources_in_repo
            .agents_files
            .iter()
            .map(|f| f.content.as_str())
            .collect();
        assert_eq!(
            contents_in_repo,
            vec!["global dotfiles agents", "in-repo agents"]
        );
        assert_eq!(
            resources_in_repo.system_prompt.as_deref(),
            Some("in-repo system")
        );

        // (c) Empty containment root normalizes to "." rather than failing canonicalize("").
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        if std::env::current_dir()
            .ok()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .is_some_and(|cwd| std::fs::canonicalize(&manifest).is_ok_and(|m| m.starts_with(&cwd)))
        {
            assert!(resolve_contained_regular_file(&manifest, Some(Path::new(""))).is_some());
        }
        assert!(resolve_contained_regular_file(&in_repo_agents, Some(Path::new(""))).is_none());
    }

    struct IsolatedHome {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous_home: Option<std::ffi::OsString>,
        previous_userprofile: Option<std::ffi::OsString>,
    }

    impl IsolatedHome {
        fn enter(home: &Path) -> Self {
            let lock = crate::packages::test_support::ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            fs::create_dir_all(home).unwrap();
            let previous_home = std::env::var_os("HOME");
            let previous_userprofile = std::env::var_os("USERPROFILE");
            std::env::set_var("HOME", home);
            std::env::set_var("USERPROFILE", home);
            Self {
                _lock: lock,
                previous_home,
                previous_userprofile,
            }
        }
    }

    impl Drop for IsolatedHome {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_userprofile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    #[test]
    fn resources_load_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(agent_dir.join("skills").join("alpha")).unwrap();
        fs::create_dir_all(cwd.join(".prime").join("agent").join("prompts")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            agent_dir.join("skills").join("alpha").join("SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nbody",
        )
        .unwrap();
        fs::write(
            cwd.join(".prime")
                .join("agent")
                .join("prompts")
                .join("fix.md"),
            "Fix $1",
        )
        .unwrap();
        fs::write(cwd.join("AGENTS.md"), "Project rules").unwrap();
        fs::write(
            cwd.join(".prime").join("agent").join("SYSTEM.md"),
            "custom system",
        )
        .unwrap();
        let resources = load_resources(ResourceLoaderOptions {
            cwd,
            agent_dir,
            ..Default::default()
        })
        .unwrap();
        assert!(resources.skills.iter().any(|s| s.name == "alpha"));
        assert!(resources.prompts.iter().any(|p| p.name == "fix"));
        assert_eq!(resources.agents_files.len(), 1);
        assert_eq!(resources.agents_files[0].content, "Project rules");
        assert_eq!(resources.system_prompt.as_deref(), Some("custom system"));
        assert!(resources.append_system_prompt.is_empty());
    }

    #[test]
    fn package_provided_skills_and_prompts_load_into_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let pkg = tmp.path().join("fixture-pkg");
        fs::create_dir_all(pkg.join("skills").join("pack-skill")).unwrap();
        fs::create_dir_all(pkg.join("prompts")).unwrap();
        fs::write(
            pkg.join("package.json"),
            r#"{"name":"fixture-pkg","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(
            pkg.join("skills").join("pack-skill").join("SKILL.md"),
            "---\nname: pack-skill\ndescription: From the package\n---\nBody",
        )
        .unwrap();
        fs::write(pkg.join("prompts").join("fix.md"), "Fix $1").unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({"packages": ["../fixture-pkg"]}).to_string(),
        )
        .unwrap();

        let resources = load_resources(ResourceLoaderOptions::new(&cwd, &agent_dir)).unwrap();
        let skill = resources
            .skills
            .iter()
            .find(|skill| skill.name == "pack-skill")
            .expect("package skill loaded");
        assert_eq!(skill.source_info.source, "../fixture-pkg");
        assert_eq!(
            skill.source_info.origin,
            crate::skills::SourceOrigin::Package
        );
        let prompt = resources
            .prompts
            .iter()
            .find(|prompt| prompt.name == "fix")
            .expect("package prompt loaded");
        assert_eq!(prompt.source_info.source, "../fixture-pkg");
    }

    #[test]
    fn project_python_skills_are_markdown_only_before_kernel_bootstrap() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let cwd = tmp.path().join("project");
        let agent_dir = tmp.path().join("agent");
        let project_skill = cwd.join(".prime/agent/skills/project-code");
        let configured_skill = tmp.path().join("configured/configured-code");
        let ancestor_skill = tmp.path().join(".agents/skills/ancestor-code");
        let user_skill = agent_dir.join("skills/user-code");
        for (dir, name) in [
            (&project_skill, "project-code"),
            (&configured_skill, "configured-code"),
            (&ancestor_skill, "ancestor-code"),
            (&user_skill, "user-code"),
        ] {
            fs::create_dir_all(dir.join("src").join(name.replace('-', "_"))).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Python skill\n---\nBody"),
            )
            .unwrap();
            fs::write(
                dir.join("pyproject.toml"),
                "[project]\nname = \"skill\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            fs::write(
                dir.join("src")
                    .join(name.replace('-', "_"))
                    .join("__init__.py"),
                "# would execute if imported\n",
            )
            .unwrap();
        }
        fs::write(
            cwd.join(".prime/agent/settings.json"),
            serde_json::json!({"skills": [configured_skill.display().to_string()] }).to_string(),
        )
        .unwrap();
        let resources = load_resources(ResourceLoaderOptions::new(&cwd, &agent_dir)).unwrap();
        for name in ["project-code", "configured-code", "ancestor-code"] {
            let project = resources
                .skills
                .iter()
                .find(|skill| skill.name == name)
                .unwrap();
            assert_eq!(project.source_info.scope, SourceScope::Project);
            assert_eq!(project.kind, SkillKind::Markdown);
            assert!(project.python.is_none());
        }
        let user = resources
            .skills
            .iter()
            .find(|skill| skill.name == "user-code")
            .unwrap();
        assert_eq!(user.source_info.scope, SourceScope::User);
        assert_eq!(user.kind, SkillKind::Python);
        let imports =
            crate::session_engine::runtime_wiring::kernel_python_skills(&resources.skills)
                .into_iter()
                .map(|skill| skill.import_name)
                .collect::<Vec<_>>();
        assert!(imports.contains(&"user_code".to_string()));
        for name in ["project_code", "configured_code", "ancestor_code"] {
            assert!(!imports.contains(&name.to_string()));
        }
    }

    #[test]
    fn project_auto_skills_win_name_collisions_over_user_auto() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(agent_dir.join("skills").join("alpha")).unwrap();
        fs::create_dir_all(
            cwd.join(".prime")
                .join("agent")
                .join("skills")
                .join("alpha"),
        )
        .unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(
            agent_dir.join("skills").join("alpha").join("SKILL.md"),
            "---\nname: alpha\ndescription: User alpha\n---\nBody",
        )
        .unwrap();
        fs::write(
            cwd.join(".prime")
                .join("agent")
                .join("skills")
                .join("alpha")
                .join("SKILL.md"),
            "---\nname: alpha\ndescription: Project alpha\n---\nBody",
        )
        .unwrap();

        let resources = load_resources(ResourceLoaderOptions::new(&cwd, &agent_dir)).unwrap();
        let alpha: Vec<_> = resources
            .skills
            .iter()
            .filter(|skill| skill.name == "alpha")
            .collect();
        assert_eq!(alpha.len(), 1, "same name resolves to one skill");
        assert_eq!(alpha[0].description, "Project alpha");
        assert_eq!(
            alpha[0].source_info.scope,
            crate::skills::SourceScope::Project
        );
        assert!(resources
            .skill_diagnostics
            .iter()
            .any(|d| matches!(d, ResourceDiagnostic::Collision { .. })));
    }

    #[test]
    fn duplicate_prompt_names_report_a_collision() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let cwd = tmp.path().join("proj");
        let project_prompts = cwd.join(".prime").join("agent").join("prompts");
        fs::create_dir_all(agent_dir.join("prompts")).unwrap();
        fs::create_dir_all(&project_prompts).unwrap();
        fs::write(agent_dir.join("prompts").join("fix.md"), "User fix").unwrap();
        fs::write(project_prompts.join("fix.md"), "Project fix").unwrap();

        let resources = load_resources(ResourceLoaderOptions::new(&cwd, &agent_dir)).unwrap();
        assert_eq!(
            resources.prompts.iter().filter(|p| p.name == "fix").count(),
            1
        );
        let collision = resources
            .skill_diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                ResourceDiagnostic::Collision { collision, .. }
                    if collision.resource_type == "prompt" =>
                {
                    Some(collision)
                }
                _ => None,
            })
            .expect("the dropped prompt is reported");
        assert_eq!(collision.name, "fix");
    }

    /// A skill directory: `SKILL.md` with `frontmatter`, plus a Python
    /// package (pyproject named `project`) when given.
    fn write_skill_dir(dir: &Path, frontmatter: &str, project: Option<&str>) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let skill_file = dir.join("SKILL.md");
        fs::write(&skill_file, format!("---\n{frontmatter}\n---\nBody")).unwrap();
        if let Some(project) = project {
            let import = dir.file_name().unwrap().to_string_lossy().replace('-', "_");
            fs::create_dir_all(dir.join("src").join(&import)).unwrap();
            fs::write(dir.join("src").join(&import).join("__init__.py"), "").unwrap();
            fs::write(
                dir.join("pyproject.toml"),
                format!("[project]\nname = \"{project}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        }
        skill_file
    }

    fn named(name: &str) -> String {
        format!("name: {name}\ndescription: The {name} skill")
    }

    fn status(name: &str, path: &Path, state: SkillState) -> SkillStatus {
        SkillStatus {
            name: name.to_string(),
            path: path.display().to_string(),
            state,
        }
    }

    /// Every state a discovered skill can be in, from one resolution: the
    /// bundled skill wins its name over a project copy (which keeps the
    /// bundled Python code importable), a project skill shadows a user one,
    /// and settings, frontmatter, and project scope each explain the rest.
    #[test]
    fn skill_statuses_explain_every_discovered_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let bundled = tmp.path().join("bundled");
        let cwd = tmp.path().join("proj");
        // Stop ancestor `.agents/skills` discovery inside this temp workspace.
        fs::create_dir_all(cwd.join(".git")).unwrap();
        let project_skills = cwd.join(".prime/agent/skills");
        let user_skills = agent_dir.join("skills");
        let bundled_goal = write_skill_dir(&bundled.join("goal"), &named("goal"), Some("goal"));
        let project_goal = write_skill_dir(&project_skills.join("goal"), &named("goal"), None);
        let project_code = write_skill_dir(
            &project_skills.join("proj-code"),
            &named("proj-code"),
            Some("x"),
        );
        let project_twin = write_skill_dir(&project_skills.join("twin"), &named("twin"), None);
        let user_twin = write_skill_dir(&user_skills.join("twin"), &named("twin"), None);
        let hidden = write_skill_dir(
            &user_skills.join("hidden"),
            &format!("{}\ndisable-model-invocation: true", named("hidden")),
            None,
        );
        let broken_yaml = "name: broken\ndescription: Runs: things";
        let broken = write_skill_dir(&user_skills.join("broken"), broken_yaml, None);
        let off = write_skill_dir(&user_skills.join("off"), &named("off"), None);
        fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({"skills": ["-skills/off"]}).to_string(),
        )
        .unwrap();

        let resources = load_resources(ResourceLoaderOptions {
            bundled_skills_dir: BundledSkillsDir::Directory(bundled),
            ..ResourceLoaderOptions::new(&cwd, &agent_dir)
        })
        .unwrap();

        let yaml_error = serde_yaml::from_str::<serde_yaml::Value>(broken_yaml).unwrap_err();
        let settings_path = agent_dir.join("settings.json").display().to_string();
        assert_eq!(
            resources.skill_statuses,
            vec![
                status(
                    "broken",
                    &broken,
                    SkillState::Invalid {
                        message: format!("invalid YAML frontmatter: {yaml_error}"),
                    },
                ),
                status("goal", &bundled_goal, SkillState::Active),
                status(
                    "goal",
                    &project_goal,
                    SkillState::IgnoredForBundled {
                        winner_path: bundled_goal.display().to_string(),
                        settings_path: settings_path.clone(),
                    },
                ),
                status("hidden", &hidden, SkillState::Hidden),
                status(
                    "off",
                    &off,
                    SkillState::Disabled {
                        by: DisabledBy::Settings,
                    },
                ),
                status("proj-code", &project_code, SkillState::ProjectCodeNotLoaded),
                status(
                    "twin",
                    &user_twin,
                    SkillState::Shadowed {
                        winner_path: project_twin.display().to_string(),
                    },
                ),
                status("twin", &project_twin, SkillState::Active),
            ]
        );
        let goal = resources
            .skills
            .iter()
            .find(|skill| skill.name == "goal")
            .unwrap();
        assert_eq!(
            goal.kind,
            SkillKind::Python,
            "the bundled code stays importable"
        );
        let collision_message = resources
            .skill_diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                ResourceDiagnostic::Collision {
                    message, collision, ..
                } if collision.name == "goal" => Some(message.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            collision_message.contains(r#""skills": ["-goal"]"#)
                && collision_message.contains(&settings_path),
            "the losing skill's diagnostic names the settings line: {collision_message}"
        );
    }

    /// `"skills": ["-<name>"]` in the global settings disables exactly the
    /// bundled skill, so the user's same-named Python skill loads instead.
    #[test]
    fn the_global_settings_line_lets_a_user_skill_replace_a_bundled_one() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = IsolatedHome::enter(&tmp.path().join("home"));
        let agent_dir = tmp.path().join("agent");
        let bundled = tmp.path().join("bundled");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let bundled_goal = write_skill_dir(&bundled.join("goal"), &named("goal"), Some("goal"));
        let user_goal = write_skill_dir(
            &agent_dir.join("skills/goal"),
            &named("goal"),
            Some("user-goal"),
        );
        let goal_file = || {
            load_resources(ResourceLoaderOptions {
                bundled_skills_dir: BundledSkillsDir::Directory(bundled.clone()),
                ..ResourceLoaderOptions::new(&cwd, &agent_dir)
            })
            .unwrap()
            .skills
            .into_iter()
            .find(|skill| skill.name == "goal")
            .map(|skill| (skill.file_path, skill.kind))
        };
        assert_eq!(goal_file(), Some((bundled_goal, SkillKind::Python)));
        fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({"skills": ["-goal"]}).to_string(),
        )
        .unwrap();
        assert_eq!(goal_file(), Some((user_goal, SkillKind::Python)));
    }
}
