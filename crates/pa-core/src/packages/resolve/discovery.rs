//! Filesystem collectors for resource discovery: recursive file collection
//! under `.gitignore`/`.ignore`/`.fdignore` rules, skill-entry scanning with
//! the `SKILL.md` stopping rule, prompt/theme auto-discovery, and the
//! `.agents/skills` ancestor scan.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;

use super::super::source::path_relative;

/// Ignore-file names consulted during resource discovery.
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

/// Skill discovery styles: `pi` reads root markdown skills in addition to
/// `SKILL.md` packages; `agents` only reads `SKILL.md` packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillDiscoveryMode {
    Pi,
    Agents,
}

/// One directory entry: name, path, and whether it is a symlink (classified
/// through the target, matching the TS `statSync`-after-readdir flow).
struct DirEntry {
    name: String,
    path: PathBuf,
}

fn read_entries_sorted(dir: &Path) -> Vec<DirEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<DirEntry> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| DirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Follow symlinks: classify an entry as (`is_dir`, `is_file`); unreadable
/// symlinks classify as nothing.
fn classify(path: &Path) -> (bool, bool) {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.is_dir(), meta.is_file()),
        Err(_) => (false, false),
    }
}

fn is_node_modules(name: &str, skip_node_modules: bool) -> bool {
    skip_node_modules && name == "node_modules"
}

/// One parsed ignore-file rule.
struct IgnoreRule {
    glob: Option<globset::GlobMatcher>,
    anchored: bool,
    negated: bool,
    dir_only: bool,
}

/// Ordered gitignore-style rule set, added incrementally as the walk enters
/// nested directories (patterns from nested files are prefixed with their
/// directory, so a single root-relative matcher stays correct).
pub(crate) struct IgnoreMatcher {
    rules: Vec<IgnoreRule>,
}

impl IgnoreMatcher {
    pub(crate) fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Add the ignore-file rules found in `dir` (relative to `root`).
    pub(crate) fn add_rules(&mut self, dir: &Path, root: &Path) {
        let relative_dir = path_relative(root, dir);
        let prefix = if relative_dir.is_empty() {
            String::new()
        } else {
            format!("{relative_dir}/")
        };
        for filename in IGNORE_FILE_NAMES {
            let Ok(content) = std::fs::read_to_string(dir.join(filename)) else {
                continue;
            };
            for line in content.split('\n').flat_map(|line| line.split('\r')) {
                if let Some(pattern) = prefix_ignore_pattern(line, &prefix) {
                    self.add_pattern(&pattern);
                }
            }
        }
    }

    fn add_pattern(&mut self, line: &str) {
        let mut pattern = line;
        let negated = pattern.starts_with('!');
        if negated {
            pattern = &pattern[1..];
        }
        let dir_only = pattern.ends_with('/');
        if dir_only {
            pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        }
        let anchored = pattern.contains('/');
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map(|glob| glob.compile_matcher())
            .ok();
        self.rules.push(IgnoreRule {
            glob,
            anchored,
            negated,
            dir_only,
        });
    }

    /// True when the root-relative path is ignored. Dirs pass `is_dir` true
    /// (the TS side passes trailing-slash paths).
    pub(crate) fn ignores(&self, rel_path: &str, is_dir: bool) -> bool {
        let path = rel_path.strip_suffix('/').unwrap_or(rel_path);
        let segments: Vec<&str> = path.split('/').collect();
        for rule in self.rules.iter().rev() {
            let Some(matcher) = rule.glob.as_ref() else {
                continue;
            };
            if rule.dir_only && !is_dir {
                continue;
            }
            let path_matched = if rule.anchored {
                matcher.is_match(path)
            } else {
                // Unanchored patterns match at any depth.
                segments
                    .iter()
                    .enumerate()
                    .any(|(index, _)| matcher.is_match(segments[index..].join("/")))
            };
            if path_matched {
                return !rule.negated;
            }
        }
        false
    }
}

/// Prepare one ignore-file line for the root-relative matcher: comments
/// drop, `!`/`\!` negation/escape prefixes and leading `/` anchors
/// normalize, and nested-directory patterns get their directory prefix
/// (returns the negation-prefixed pattern, `None` for blank/comment).
fn prefix_ignore_pattern(line: &str, prefix: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("\\#") {
        return None;
    }

    let mut pattern = line;
    let mut negated = false;
    if let Some(rest) = pattern.strip_prefix('!') {
        negated = true;
        pattern = rest;
    } else if let Some(rest) = pattern.strip_prefix("\\!") {
        pattern = rest;
    }
    let rooted = pattern.starts_with('/');
    if rooted {
        pattern = &pattern[1..];
    }

    // A pattern without an inner '/' matches at any depth below its file.
    let anywhere = !rooted && !pattern.trim_end_matches('/').contains('/');
    let prefixed = if prefix.is_empty() {
        pattern.to_string()
    } else if anywhere {
        format!("{prefix}**/{pattern}")
    } else {
        format!("{prefix}{pattern}")
    };
    if negated {
        Some(format!("!{prefixed}"))
    } else {
        Some(prefixed)
    }
}

/// File-name suffixes recognized per resource type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Markdown,
    Json,
}

/// Lowercase file-name extension test (a bare `.md` name has no extension and
/// does not match).
fn extension_is(name: &str, wanted: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| wanted.contains(&ext))
}

impl FileKind {
    fn matches(self, name: &str) -> bool {
        match self {
            FileKind::Markdown => extension_is(name, &["md"]),
            FileKind::Json => extension_is(name, &["json"]),
        }
    }
}

/// Collect all files of a kind under `dir`, honoring ignore rules and
/// skipping dotfiles and `node_modules`.
const MAX_DISCOVERY_DEPTH: usize = 32;
const MAX_ALIAS_REVISITS: usize = 256;

struct WalkBudget {
    ancestors: std::collections::HashSet<PathBuf>,
    seen: std::collections::HashSet<PathBuf>,
    alias_revisits: usize,
}

impl WalkBudget {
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

pub(crate) fn collect_files(dir: &Path, kind: FileKind) -> Vec<PathBuf> {
    let mut matcher = IgnoreMatcher::new();
    let mut budget = WalkBudget::new(dir);
    collect_files_inner(dir, kind, true, &mut matcher, dir, &mut budget, 0)
}

fn collect_files_inner(
    dir: &Path,
    kind: FileKind,
    skip_node_modules: bool,
    matcher: &mut IgnoreMatcher,
    root: &Path,
    budget: &mut WalkBudget,
    depth: usize,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if !dir.exists() {
        return files;
    }
    matcher.add_rules(dir, root);
    for entry in read_entries_sorted(dir) {
        if entry.name.starts_with('.') {
            continue;
        }
        if is_node_modules(&entry.name, skip_node_modules) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        if matcher.ignores(&rel_path, is_dir) {
            continue;
        }
        if is_dir {
            let Some(canonical) = budget.enter(&entry.path, depth) else {
                continue;
            };
            files.extend(collect_files_inner(
                &entry.path,
                kind,
                skip_node_modules,
                matcher,
                root,
                budget,
                depth + 1,
            ));
            budget.leave(&canonical);
        } else if is_file && kind.matches(&entry.name) {
            files.push(entry.path);
        }
    }
    files
}

/// Scan one directory level for skill entries: a `SKILL.md` file present in
/// the directory stops the scan there.
pub(crate) fn collect_skill_entries(dir: &Path, mode: SkillDiscoveryMode) -> Vec<PathBuf> {
    let mut matcher = IgnoreMatcher::new();
    let mut budget = WalkBudget::new(dir);
    collect_skill_entries_inner(dir, mode, &mut matcher, dir, &mut budget, 0)
}

fn collect_skill_entries_inner(
    dir: &Path,
    mode: SkillDiscoveryMode,
    matcher: &mut IgnoreMatcher,
    root: &Path,
    budget: &mut WalkBudget,
    depth: usize,
) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    matcher.add_rules(dir, root);
    let dir_entries = read_entries_sorted(dir);

    for entry in &dir_entries {
        if entry.name != "SKILL.md" {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        if !is_dir && is_file && !matcher.ignores(&rel_path, false) {
            entries.push(entry.path.clone());
            return entries;
        }
    }

    for entry in dir_entries {
        if entry.name.starts_with('.') || is_node_modules(&entry.name, true) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        // Root markdown skills apply only in `pi` mode at the scan root.
        if mode == SkillDiscoveryMode::Pi
            && dir == root
            && !is_dir
            && is_file
            && extension_is(&entry.name, &["md"])
            && !matcher.ignores(&rel_path, false)
        {
            entries.push(entry.path.clone());
            continue;
        }
        if !is_dir {
            continue;
        }
        if matcher.ignores(&rel_path, true) {
            continue;
        }
        let Some(canonical) = budget.enter(&entry.path, depth) else {
            continue;
        };
        entries.extend(collect_skill_entries_inner(
            &entry.path,
            mode,
            matcher,
            root,
            budget,
            depth + 1,
        ));
        budget.leave(&canonical);
    }
    entries
}

/// Auto-discovery of top-level `.md` prompt files (no recursion).
pub(crate) fn collect_auto_prompt_entries(dir: &Path) -> Vec<PathBuf> {
    collect_top_level_files(dir, FileKind::Markdown)
}

/// Auto-discovery of top-level `.json` theme files (no recursion).
pub(crate) fn collect_auto_theme_entries(dir: &Path) -> Vec<PathBuf> {
    collect_top_level_files(dir, FileKind::Json)
}

fn collect_top_level_files(dir: &Path, kind: FileKind) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    let mut matcher = IgnoreMatcher::new();
    matcher.add_rules(dir, dir);
    for entry in read_entries_sorted(dir) {
        if entry.name.starts_with('.') || is_node_modules(&entry.name, true) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(dir, &entry.path);
        if matcher.ignores(&rel_path, is_dir) {
            continue;
        }
        if !is_dir && is_file && kind.matches(&entry.name) {
            entries.push(entry.path);
        }
    }
    entries
}

/// The `pi` manifest in a package's `package.json` (parse failures are no
/// manifest, per the TS product).
pub(crate) fn read_pi_manifest(package_root: &Path) -> Option<super::PiManifest> {
    let package_json = package_root.join("package.json");
    if !package_json.exists() {
        return None;
    }
    read_pi_manifest_file(&package_json)
}

fn read_pi_manifest_file(package_json: &Path) -> Option<super::PiManifest> {
    let content = std::fs::read_to_string(package_json).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    let pi = value.get("pi")?.as_object()?;
    Some(super::PiManifest {
        skills: string_array(pi.get("skills")),
        prompts: string_array(pi.get("prompts")),
        themes: string_array(pi.get("themes")),
    })
}

fn string_array(value: Option<&serde_json::Value>) -> Option<Vec<String>> {
    match value {
        Some(serde_json::Value::Array(entries)) => Some(
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect(),
        ),
        _ => None,
    }
}

/// Collect resource files from a directory by kind: skills use the
/// skill-entry scanner, others recursive file collection.
pub(crate) fn collect_resource_files(
    dir: &Path,
    resource_type: super::ResourceType,
) -> Vec<PathBuf> {
    match resource_type {
        super::ResourceType::Skills => collect_skill_entries(dir, SkillDiscoveryMode::Pi),
        super::ResourceType::Prompts => collect_files(dir, FileKind::Markdown),
        super::ResourceType::Themes => collect_files(dir, FileKind::Json),
    }
}

/// Find the nearest ancestor containing a `.git` entry.
fn find_git_repo_root(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = start_dir.to_path_buf();
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        let parent = dir.parent()?;
        if parent == dir {
            return None;
        }
        dir = parent.to_path_buf();
    }
}

/// Every ancestor's `.agents/skills` directory from the start dir up to the
/// git repo root (or the filesystem root outside a repo), nearest first.
pub(crate) fn collect_ancestor_agents_skill_dirs(start_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let git_root = find_git_repo_root(start_dir);
    let mut dir = start_dir.to_path_buf();
    loop {
        dirs.push(dir.join(".agents").join("skills"));
        if git_root.as_deref() == Some(dir.as_path()) {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent.to_path_buf();
    }
    dirs
}

#[cfg(test)]
mod discovery_bounds_tests {
    #[cfg(unix)]
    use super::MAX_ALIAS_REVISITS;
    use super::{
        collect_files, collect_skill_entries, FileKind, SkillDiscoveryMode, MAX_DISCOVERY_DEPTH,
    };

    #[cfg(unix)]
    #[test]
    fn collect_files_and_skills_break_cyclic_directory_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("good.md"), "# ok").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(
            dir.path().join("sub/SKILL.md"),
            "---
name: sub
description: ok
---
",
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop_a")).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop_b")).unwrap();

        let files = collect_files(dir.path(), FileKind::Markdown);
        assert_eq!(
            files.len(),
            2,
            "cyclic symlinks must not produce duplicate entries: {files:?}"
        );
        assert!(files.iter().any(|p| p.ends_with("good.md")));
        assert!(files.iter().any(|p| p.ends_with("sub/SKILL.md")));

        let skills = collect_skill_entries(dir.path(), SkillDiscoveryMode::Pi);
        assert_eq!(
            skills.len(),
            2,
            "expected only root good.md and sub/SKILL.md with zero cycle duplicates: {skills:?}"
        );
        assert!(skills.iter().any(|p| p.ends_with("sub/SKILL.md")));
    }

    #[cfg(unix)]
    #[test]
    fn non_cyclic_sibling_symlink_aliases_preserve_unignored_resources() {
        let workspace = tempfile::tempdir().unwrap();
        let target = workspace.path().join("shared_target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("note.md"), "# note").unwrap();
        std::fs::write(
            target.join("SKILL.md"),
            "---
name: shared
description: ok
---
",
        )
        .unwrap();

        let root = workspace.path().join("scan");
        std::fs::create_dir(&root).unwrap();
        // Ignore the alphabetically first alias's contents; the second alias must still be discovered.
        std::fs::write(
            root.join(".gitignore"),
            "a_alias/*.md
",
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, root.join("a_alias")).unwrap();
        std::os::unix::fs::symlink(&target, root.join("z_alias")).unwrap();

        let files = collect_files(&root, FileKind::Markdown);
        assert!(
            files.iter().any(|p| p.ends_with("z_alias/note.md")),
            "second non-cyclic alias must not be hidden by ignored first alias: {files:?}"
        );

        let skills = collect_skill_entries(&root, SkillDiscoveryMode::Pi);
        assert!(
            skills.iter().any(|p| p.ends_with("z_alias/SKILL.md")),
            "second non-cyclic alias skill must not be hidden by ignored first alias: {skills:?}"
        );
    }

    #[test]
    fn collect_files_and_skills_stop_past_max_discovery_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut cursor = dir.path().to_path_buf();
        for i in 0..=(MAX_DISCOVERY_DEPTH + 4) {
            cursor = cursor.join(format!("d{i}"));
            std::fs::create_dir(&cursor).unwrap();
        }
        std::fs::write(cursor.join("too_deep.md"), "# deep").unwrap();
        std::fs::write(
            cursor.join("SKILL.md"),
            "---
name: deep
description: deep
---
",
        )
        .unwrap();

        assert!(collect_files(dir.path(), FileKind::Markdown).is_empty());
        assert!(collect_skill_entries(dir.path(), SkillDiscoveryMode::Pi).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn alias_revisit_budget_caps_repeated_aliases_without_starving_unique_dirs() {
        let workspace = tempfile::tempdir().unwrap();
        let shared = workspace.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("dup.md"), "# dup").unwrap();

        let root = workspace.path().join("scan");
        std::fs::create_dir(&root).unwrap();
        for i in 0..(MAX_ALIAS_REVISITS + 10) {
            std::os::unix::fs::symlink(&shared, root.join(format!("a_{i:04}"))).unwrap();
        }
        let unique = root.join("z_unique");
        std::fs::create_dir(&unique).unwrap();
        std::fs::write(unique.join("unique.md"), "# unique").unwrap();

        let files = collect_files(&root, FileKind::Markdown);
        assert!(
            files.iter().any(|p| p.ends_with("z_unique/unique.md")),
            "exhausting alias_revisits must never starve unique directories"
        );
        let dup_count = files.iter().filter(|p| p.ends_with("dup.md")).count();
        assert_eq!(
            dup_count,
            MAX_ALIAS_REVISITS + 1,
            "shared target is visited once as unique plus MAX_ALIAS_REVISITS alias revisits"
        );
    }
}
