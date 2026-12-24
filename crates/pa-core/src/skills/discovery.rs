//! Skill directory discovery.

use std::path::{Path, PathBuf};

use super::diagnostics::ResourceDiagnostic;
use super::frontmatter::parse_frontmatter;
use super::skill_markdown_name;
use super::{
    create_synthetic_source_info, validate_skill_description, validate_skill_name, Skill,
    SkillKind, SkillPythonMetadata, SourceScope,
};

/// Sources that pick up a synthetic scope.
fn scope_for_source(source: &str) -> SourceScope {
    match source {
        "user" => SourceScope::User,
        "project" => SourceScope::Project,
        _ => SourceScope::Temporary,
    }
}

fn python_import_name_for_skill(name: &str) -> String {
    name.replace('-', "_")
}

fn is_valid_python_import_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn detect_python_skill(
    skill_dir: &Path,
    name: &str,
    diagnostics: &mut Vec<ResourceDiagnostic>,
) -> Option<SkillPythonMetadata> {
    let pyproject_path = skill_dir.join("pyproject.toml");
    if !pyproject_path.is_file() {
        return None;
    }
    let import_name = python_import_name_for_skill(name);
    if !is_valid_python_import_name(&import_name) {
        diagnostics.push(ResourceDiagnostic::Warning {
            message: format!("python skill import name \"{import_name}\" is invalid"),
            path: Some(pyproject_path.display().to_string()),
        });
        return None;
    }
    let package_init_path = skill_dir.join("src").join(&import_name).join("__init__.py");
    if !package_init_path.is_file() {
        diagnostics.push(ResourceDiagnostic::Warning {
            message: format!("python skill package src/{import_name}/__init__.py not found"),
            path: Some(pyproject_path.display().to_string()),
        });
        return None;
    }
    Some(SkillPythonMetadata {
        import_name,
        package_path: skill_dir.to_path_buf(),
        pyproject_path,
    })
}

/// Load a single skill file (SKILL.md or root .md).
pub(crate) fn load_skill_from_file(
    file_path: &Path,
    source: &str,
) -> (Option<Skill>, Vec<ResourceDiagnostic>) {
    let mut diagnostics = Vec::new();
    let raw_content = match std::fs::read_to_string(file_path) {
        Ok(content) => content,
        Err(error) => {
            diagnostics.push(ResourceDiagnostic::Warning {
                message: error.to_string(),
                path: Some(file_path.display().to_string()),
            });
            return (None, diagnostics);
        }
    };
    let frontmatter = match parse_frontmatter(&raw_content).0 {
        Ok(frontmatter) => frontmatter,
        Err(error) => {
            diagnostics.push(ResourceDiagnostic::Warning {
                message: format!("invalid YAML frontmatter: {error}"),
                path: Some(file_path.display().to_string()),
            });
            return (None, diagnostics);
        }
    };
    let skill_dir = file_path.parent().unwrap_or_else(|| Path::new("."));
    let parent_dir_name = skill_dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();

    let description = frontmatter
        .get("description")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    for error in validate_skill_description(&description) {
        diagnostics.push(ResourceDiagnostic::Warning {
            message: error,
            path: Some(file_path.display().to_string()),
        });
    }

    // TS `frontmatter.name || parentDirName`: a falsy name (missing or the
    // empty string) falls back to the parent directory name.
    let name = frontmatter
        .get("name")
        .and_then(|value| value.as_str())
        .filter(|name| !name.is_empty())
        .map_or_else(|| parent_dir_name.clone(), str::to_string);

    for error in validate_skill_name(&name, &parent_dir_name) {
        diagnostics.push(ResourceDiagnostic::Warning {
            message: error,
            path: Some(file_path.display().to_string()),
        });
    }

    if description.trim().is_empty() {
        return (None, diagnostics);
    }

    let python = if file_path.file_name().is_some_and(|n| n == "SKILL.md") {
        detect_python_skill(skill_dir, &name, &mut diagnostics)
    } else {
        None
    };
    let skill = Skill {
        name,
        description,
        file_path: file_path.to_path_buf(),
        base_dir: skill_dir.to_path_buf(),
        source_info: create_synthetic_source_info(
            &file_path.display().to_string(),
            source,
            scope_for_source(source),
            Some(&skill_dir.display().to_string()),
        ),
        disable_model_invocation: frontmatter
            .get("disable-model-invocation")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        kind: if python.is_some() {
            SkillKind::Python
        } else {
            SkillKind::Markdown
        },
        python,
    };
    (Some(skill), diagnostics)
}

/// The ignore rules in effect while descending: every `.gitignore`, `.ignore`,
/// and `.fdignore` line seen so far, rewritten relative to `root`. Each
/// subdirectory gets its own copy, so rules never leak to siblings; the matcher
/// rebuilds on demand.
#[derive(Clone)]
struct DiscoveryState {
    root: PathBuf,
    lines: Vec<String>,
}

impl DiscoveryState {
    fn add_ignore_rules(&mut self, dir: &Path) {
        let relative = dir.strip_prefix(&self.root).unwrap_or(dir);
        let mut prefix = String::new();
        for component in relative.components() {
            prefix.push_str(&escape_glob(&component.as_os_str().to_string_lossy()));
            prefix.push('/');
        }
        for filename in [".gitignore", ".ignore", ".fdignore"] {
            let ignore_path = dir.join(filename);
            let Ok(content) = std::fs::read_to_string(&ignore_path) else {
                continue;
            };
            self.lines.extend(
                content
                    .lines()
                    .filter_map(|line| prefix_ignore_pattern(line, &prefix)),
            );
        }
    }

    fn ignores(&self, path: &Path, is_dir: bool) -> bool {
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&self.root);
        for line in &self.lines {
            let _ = builder.add_line(None, line);
        }
        let matcher = builder
            .build()
            .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty());
        matches!(matcher.matched(path, is_dir), ignore::Match::Ignore(_))
    }
}

/// Escape the gitignore glob metacharacters in a literal path component.
fn escape_glob(literal: &str) -> String {
    let mut escaped = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(ch, '[' | '*' | '?' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn strip_unescaped_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0;
        let mut i = end - 1;
        while i > 0 && bytes[i - 1] == b'\\' {
            backslashes += 1;
            i -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

fn prefix_ignore_pattern(line: &str, prefix: &str) -> Option<String> {
    let line = strip_unescaped_trailing_spaces(line);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("\\#") {
        return None;
    }
    let (negated, rest) = if let Some(rest) = line.strip_prefix('!') {
        (true, rest)
    } else {
        (false, line)
    };
    if rest.is_empty() {
        return None;
    }
    let (anchored, body) = if let Some(body) = rest.strip_prefix('/') {
        (true, body)
    } else {
        (false, rest)
    };
    if body.is_empty() {
        return None;
    }
    let has_internal_slash = body.trim_end_matches('/').contains('/');
    let prefixed = if anchored || has_internal_slash {
        format!("/{prefix}{body}")
    } else if prefix.is_empty() {
        body.to_string()
    } else {
        format!("/{prefix}**/{body}")
    };
    Some(if negated {
        format!("!{prefixed}")
    } else {
        prefixed
    })
}

pub struct LoadSkillsFromDirResult {
    pub skills: Vec<Skill>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// Discovery rules:
/// - a directory containing SKILL.md is a skill root; no further recursion
/// - otherwise direct .md children of the root count as skills
/// - recurse into subdirectories looking for SKILL.md
const MAX_DISCOVERY_DEPTH: usize = 32;
const MAX_ALIAS_REVISITS: usize = 256;

struct SkillWalkBudget {
    ancestors: std::collections::HashSet<PathBuf>,
    seen: std::collections::HashSet<PathBuf>,
    alias_revisits: usize,
}

impl SkillWalkBudget {
    fn new(root: &Path) -> Self {
        let mut ancestors = std::collections::HashSet::new();
        let mut seen = std::collections::HashSet::new();
        if let Ok(canonical) = std::fs::canonicalize(root) {
            ancestors.insert(canonical.clone());
            seen.insert(canonical);
        }
        Self {
            ancestors,
            seen,
            alias_revisits: 0,
        }
    }

    fn enter(&mut self, path: &Path, depth: usize) -> Option<PathBuf> {
        if depth >= MAX_DISCOVERY_DEPTH {
            return None;
        }
        let canonical = std::fs::canonicalize(path).ok()?;
        if self.ancestors.contains(&canonical) {
            return None;
        }
        if !self.seen.insert(canonical.clone()) {
            if self.alias_revisits >= MAX_ALIAS_REVISITS {
                return None;
            }
            self.alias_revisits += 1;
        }
        self.ancestors.insert(canonical.clone());
        Some(canonical)
    }

    fn leave(&mut self, canonical: &Path) {
        self.ancestors.remove(canonical);
    }
}

#[must_use]
pub fn load_skills_from_dir(dir: &Path, source: &str) -> LoadSkillsFromDirResult {
    let state = DiscoveryState {
        root: dir.to_path_buf(),
        lines: Vec::new(),
    };
    let mut budget = SkillWalkBudget::new(dir);
    load_skills_from_dir_internal(dir, source, true, state, &mut budget, 0)
}

fn load_skills_from_dir_internal(
    dir: &Path,
    source: &str,
    include_root_files: bool,
    mut state: DiscoveryState,
    budget: &mut SkillWalkBudget,
    depth: usize,
) -> LoadSkillsFromDirResult {
    let mut result = LoadSkillsFromDirResult {
        skills: Vec::new(),
        diagnostics: Vec::new(),
    };
    if !dir.is_dir() {
        return result;
    }
    state.add_ignore_rules(dir);

    let Ok(entries) = std::fs::read_dir(dir) else {
        return result;
    };
    let mut names: Vec<(PathBuf, bool, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name != "SKILL.md" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::metadata(&path).ok();
        let is_file = meta.as_ref().is_some_and(std::fs::Metadata::is_file);
        names.push((path, is_file, false));
    }
    // A loadable SKILL.md in this directory: stop after loading it. An ignored
    // or non-file SKILL.md falls through to the subdirectory walk.
    if let Some((path, is_file, _)) = names.first() {
        if *is_file && !state.ignores(path, false) {
            let (skill, file_diagnostics) = load_skill_from_file(path, source);
            result.skills.extend(skill);
            result.diagnostics.extend(file_diagnostics);
            return result;
        }
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::metadata(&path).ok();
        let (is_dir, is_file) = match meta {
            Some(meta) => (meta.is_dir(), meta.is_file()),
            None => continue,
        };
        if state.ignores(&path, is_dir) {
            continue;
        }
        if is_dir {
            let Some(canonical) = budget.enter(&path, depth) else {
                continue;
            };
            let sub = load_skills_from_dir_internal(
                &path,
                source,
                false,
                state.clone(),
                budget,
                depth + 1,
            );
            budget.leave(&canonical);
            result.skills.extend(sub.skills);
            result.diagnostics.extend(sub.diagnostics);
            continue;
        }
        if !is_file || !include_root_files || !skill_markdown_name(&name) {
            continue;
        }
        let (skill, file_diagnostics) = load_skill_from_file(&path, source);
        result.skills.extend(skill);
        result.diagnostics.extend(file_diagnostics);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).expect("create skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test skill {name}\n---\n# {name}\n"),
        )
        .expect("write SKILL.md");
    }

    fn skill_names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = load_skills_from_dir(root, "user")
            .skills
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn nested_gitignore_prefix_escapes_glob_metacharacters_in_directory_names() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let group = dir.path().join("group[1]");
        std::fs::create_dir_all(&group).expect("create group dir");
        std::fs::write(group.join(".gitignore"), "/hidden/\n").expect("write .gitignore");
        write_skill(&group.join("hidden"), "hidden");
        write_skill(&group.join("shown"), "shown");

        assert_eq!(skill_names(dir.path()), vec!["shown"]);
    }

    #[test]
    fn ignored_skill_md_still_discovers_nested_skills() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let group = dir.path().join("group");
        write_skill(&group, "group");
        std::fs::write(group.join(".gitignore"), "/SKILL.md\n").expect("write .gitignore");
        write_skill(&group.join("nested"), "nested");

        assert_eq!(skill_names(dir.path()), vec!["nested"]);
    }

    #[test]
    fn root_anchored_gitignore_ignores_only_root_directory_not_nested_match() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join(".gitignore"), "/sample/\n").expect("write .gitignore");
        write_skill(&dir.path().join("sample/root-demo"), "root-demo");
        write_skill(&dir.path().join("group/sample/nested-demo"), "nested-demo");

        assert_eq!(skill_names(dir.path()), vec!["nested-demo"]);
    }

    #[test]
    fn negated_root_anchored_rule_re_includes_only_root_match() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join(".gitignore"), "sample/\n!/sample/\n")
            .expect("write .gitignore");
        write_skill(&dir.path().join("sample/root-demo"), "root-demo");
        write_skill(&dir.path().join("group/sample/nested-demo"), "nested-demo");

        assert_eq!(skill_names(dir.path()), vec!["root-demo"]);
    }

    #[test]
    fn nested_gitignore_anchors_relative_to_its_own_directory_without_leaking_to_siblings() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("group")).expect("create group");
        std::fs::write(
            dir.path().join("group/.gitignore"),
            "/sample/\nlocal-skip/\n",
        )
        .expect("write nested .gitignore");

        write_skill(&dir.path().join("sample/top-demo"), "top-demo");
        write_skill(
            &dir.path().join("group/sample/group-root-demo"),
            "group-root-demo",
        );
        write_skill(
            &dir.path().join("group/sub/sample/group-nested-demo"),
            "group-nested-demo",
        );
        write_skill(
            &dir.path().join("group/sub/local-skip/hidden-local"),
            "hidden-local",
        );
        write_skill(
            &dir.path().join("sibling/local-skip/sibling-visible"),
            "sibling-visible",
        );

        assert_eq!(
            skill_names(dir.path()),
            vec!["group-nested-demo", "sibling-visible", "top-demo"]
        );
    }

    #[test]
    fn trailing_spaces_in_gitignore_do_not_anchor_unanchored_dir_rule() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join(".gitignore"), "sample/   \n").expect("write .gitignore");
        write_skill(&dir.path().join("sample/root-demo"), "root-demo");
        write_skill(&dir.path().join("group/sample/nested-demo"), "nested-demo");
        write_skill(&dir.path().join("group/keep-demo"), "keep-demo");

        assert_eq!(skill_names(dir.path()), vec!["keep-demo"]);
    }

    #[test]
    fn bare_negation_in_nested_gitignore_does_not_re_include_ignored_subtree() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join(".gitignore"), "blocked/\n").expect("write root .gitignore");
        std::fs::create_dir_all(dir.path().join("group")).expect("create group");
        std::fs::write(dir.path().join("group/.gitignore"), "!\n!   \n!/\n")
            .expect("write nested .gitignore");
        write_skill(&dir.path().join("group/blocked/hidden-demo"), "hidden-demo");
        write_skill(&dir.path().join("group/visible-demo"), "visible-demo");

        assert_eq!(skill_names(dir.path()), vec!["visible-demo"]);
    }
}

#[cfg(test)]
mod discovery_bounds_tests {
    #[cfg(unix)]
    use super::MAX_ALIAS_REVISITS;
    use super::{load_skills_from_dir, MAX_DISCOVERY_DEPTH};

    #[cfg(unix)]
    #[test]
    fn load_skills_from_dir_breaks_cyclic_symlinks_and_keeps_valid_skills() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("valid-skill");
        std::fs::create_dir(&valid).unwrap();
        std::fs::write(
            valid.join("SKILL.md"),
            "---
name: valid-skill
description: Valid skill
---
body
",
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop-a")).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop-b")).unwrap();

        let result = load_skills_from_dir(dir.path(), "user");
        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].name, "valid-skill");
    }

    #[test]
    fn load_skills_from_dir_stops_past_max_discovery_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut cursor = dir.path().to_path_buf();
        for i in 0..=(MAX_DISCOVERY_DEPTH + 4) {
            cursor = cursor.join(format!("d{i}"));
            std::fs::create_dir(&cursor).unwrap();
        }
        std::fs::write(
            cursor.join("SKILL.md"),
            "---
name: too-deep
description: Too deep
---
body
",
        )
        .unwrap();

        let result = load_skills_from_dir(dir.path(), "user");
        assert!(result.skills.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn alias_revisit_budget_caps_repeated_aliases_without_starving_unique_skills() {
        let workspace = tempfile::tempdir().unwrap();
        let shared = workspace.path().join("shared-skill");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(
            shared.join("SKILL.md"),
            "---
name: shared-skill
description: Shared
---
body
",
        )
        .unwrap();

        let root = workspace.path().join("scan");
        std::fs::create_dir(&root).unwrap();
        for i in 0..(MAX_ALIAS_REVISITS + 10) {
            std::os::unix::fs::symlink(&shared, root.join(format!("a-{i:04}"))).unwrap();
        }
        let unique = root.join("z-unique");
        std::fs::create_dir(&unique).unwrap();
        std::fs::write(
            unique.join("SKILL.md"),
            "---
name: z-unique
description: Unique
---
body
",
        )
        .unwrap();

        let result = load_skills_from_dir(&root, "user");
        assert!(
            result.skills.iter().any(|skill| skill.name == "z-unique"),
            "exhausting alias_revisits must never starve unique skills"
        );
        let shared_count = result
            .skills
            .iter()
            .filter(|skill| skill.name == "shared-skill")
            .count();
        assert_eq!(shared_count, MAX_ALIAS_REVISITS + 1);
    }
}
