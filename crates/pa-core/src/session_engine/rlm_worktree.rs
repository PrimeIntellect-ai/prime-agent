use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

/// A detached git worktree provisioned for an isolated `rlm.spawn(..., worktree=True)` child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub repo_root: PathBuf,
    pub worktree_root: PathBuf,
    pub child_cwd: PathBuf,
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("run git {:?} in {}", args, dir.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            detail
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("create private worktree parent dir {}", path.display()))?;
    crate::platform::perms::restrict_dir(path)
        .with_context(|| format!("restrict permissions on {}", path.display()))?;
    Ok(())
}

/// Provision a detached git worktree at `HEAD` under `<child_session_dir>/worktree`.
///
/// Preserves any subdirectory offset of `resolved_cwd` inside the git repository
/// root so a child spawned from `<repo>/crates/pa-core` starts in
/// `<worktree>/crates/pa-core`.
///
/// # Errors
///
/// Returns an actionable error when `resolved_cwd` is not inside a git worktree,
/// when `HEAD` does not resolve to a commit, when `git worktree add` fails, or
/// when the parent's subdirectory offset does not exist at `HEAD`.
pub fn provision_child_worktree(
    resolved_cwd: &Path,
    child_session_dir: &Path,
) -> Result<ProvisionedWorktree> {
    let toplevel = run_git(resolved_cwd, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        anyhow::anyhow!(
            "rlm.spawn worktree=True requires a git repository, but {} is not inside a git worktree",
            resolved_cwd.display()
        )
    })?;
    let repo_root = PathBuf::from(&toplevel);
    if run_git(&repo_root, &["rev-parse", "--verify", "HEAD"]).is_err() {
        bail!(
            "rlm.spawn worktree=True requires at least one commit at HEAD in {}",
            repo_root.display()
        );
    }

    let canonical_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let canonical_cwd =
        std::fs::canonicalize(resolved_cwd).unwrap_or_else(|_| resolved_cwd.to_path_buf());
    let rel_subdir = canonical_cwd
        .strip_prefix(&canonical_root)
        .unwrap_or_else(|_| Path::new(""))
        .to_path_buf();

    ensure_private_dir(child_session_dir)?;
    let worktree_root = child_session_dir.join("worktree");
    let worktree_str = worktree_root.to_string_lossy().into_owned();
    run_git(
        &repo_root,
        &["worktree", "add", "--detach", &worktree_str, "HEAD"],
    )?;

    let child_cwd = if rel_subdir.as_os_str().is_empty() {
        worktree_root.clone()
    } else {
        worktree_root.join(&rel_subdir)
    };
    if !child_cwd.is_dir() {
        remove_child_worktree(&repo_root, &worktree_root);
        bail!(
            "rlm.spawn worktree=True subdirectory {} does not exist at HEAD in {}",
            rel_subdir.display(),
            repo_root.display()
        );
    }

    Ok(ProvisionedWorktree {
        repo_root,
        worktree_root,
        child_cwd,
    })
}

/// Detect an existing provisioned worktree at `<child_session_dir>/worktree`
/// (used when re-hydrating child records after a daemon restart).
#[must_use]
pub fn detect_child_worktree(child_session_dir: &Path) -> Option<ProvisionedWorktree> {
    let worktree_root = child_session_dir.join("worktree");
    if !worktree_root.is_dir() {
        return None;
    }
    let common_dir = run_git(&worktree_root, &["rev-parse", "--git-common-dir"]).ok()?;
    let common_path = {
        let p = PathBuf::from(common_dir);
        if p.is_absolute() {
            p
        } else {
            worktree_root.join(p)
        }
    };
    Some(ProvisionedWorktree {
        repo_root: common_path,
        child_cwd: worktree_root.clone(),
        worktree_root,
    })
}

/// Best-effort removal of any nested descendant subagent worktrees created under
/// `<agent_dir>/session-artifacts/<session_id>/sub-*` when a parent subagent is
/// explicitly deleted.
pub fn remove_descendant_worktrees(agent_dir: &Path, root_session_id: Option<&str>) {
    let Some(root_id) = root_session_id.filter(|id| !id.trim().is_empty()) else {
        return;
    };
    let artifacts_root = agent_dir.join("session-artifacts");
    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    visited.insert(root_id.to_string());
    queue.push_back(root_id.to_string());

    while let Some(session_id) = queue.pop_front() {
        let children_dir = artifacts_root.join(&session_id);
        let Ok(entries) = std::fs::read_dir(&children_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let child_dir = entry.path();
            if !child_dir.is_dir() {
                continue;
            }
            if !entry.file_name().to_string_lossy().starts_with("sub-") {
                continue;
            }
            if let Ok(files) = std::fs::read_dir(&child_dir) {
                for file in files.flatten() {
                    let path = file.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        if let Some(header) = crate::session::manager::read_session_header(&path) {
                            if visited.insert(header.id.clone()) {
                                queue.push_back(header.id);
                            }
                        }
                    }
                }
            }
            if let Some(wt) = detect_child_worktree(&child_dir) {
                remove_child_worktree(&wt.repo_root, &wt.worktree_root);
            }
        }
    }
}

/// Best-effort removal of a provisioned child git worktree and its git metadata.
pub fn remove_child_worktree(repo_root: &Path, worktree_root: &Path) {
    let worktree_str = worktree_root.to_string_lossy().into_owned();
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "remove", "--force", &worktree_str])
        .output();
    if worktree_root.exists() {
        let _ = std::fs::remove_dir_all(worktree_root);
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["worktree", "prune"])
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo_with_commit(dir: &Path) -> PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("crates/sub")).unwrap();
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        std::fs::write(repo.join("crates/sub/file.txt"), "sub\n").unwrap();
        run_git(&repo, &["init"]).unwrap();
        run_git(&repo, &["config", "user.email", "test@example.com"]).unwrap();
        run_git(&repo, &["config", "user.name", "Test User"]).unwrap();
        run_git(&repo, &["add", "."]).unwrap();
        run_git(&repo, &["commit", "-m", "initial"]).unwrap();
        repo
    }

    #[test]
    fn rejects_non_git_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let non_git = tmp.path().join("plain");
        std::fs::create_dir_all(&non_git).unwrap();
        let err = provision_child_worktree(&non_git, &tmp.path().join("child")).unwrap_err();
        assert!(
            err.to_string().contains("not inside a git worktree"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn rejects_unborn_head_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("empty-repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]).unwrap();
        let err = provision_child_worktree(&repo, &tmp.path().join("child")).unwrap_err();
        assert!(
            err.to_string().contains("at least one commit at HEAD"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn provisions_detached_worktree_preserves_subdir_and_removes_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo_with_commit(tmp.path());
        let parent_head = run_git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let child_dir = tmp.path().join("sessions/sub-1");

        let provisioned = provision_child_worktree(&repo.join("crates/sub"), &child_dir).unwrap();
        assert_eq!(provisioned.worktree_root, child_dir.join("worktree"));
        assert_eq!(provisioned.child_cwd, child_dir.join("worktree/crates/sub"));
        assert!(provisioned.child_cwd.is_dir());
        assert_eq!(
            run_git(&provisioned.worktree_root, &["rev-parse", "HEAD"]).unwrap(),
            parent_head
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&child_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        // Edits in the worktree stay isolated from the parent repo.
        std::fs::write(provisioned.child_cwd.join("isolated.txt"), "child edit\n").unwrap();
        assert!(!repo.join("crates/sub/isolated.txt").exists());

        remove_child_worktree(&provisioned.repo_root, &provisioned.worktree_root);
        assert!(!provisioned.worktree_root.exists());
        let list = run_git(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains(&provisioned.worktree_root.to_string_lossy().to_string()));
    }

    #[test]
    fn concurrent_provisions_produce_disjoint_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = init_repo_with_commit(tmp.path());
        let mut handles = Vec::new();
        for idx in 0..4 {
            let repo_c = repo.clone();
            let child_dir = tmp.path().join(format!("sessions/sub-{idx}"));
            handles.push(std::thread::spawn(move || {
                provision_child_worktree(&repo_c, &child_dir).unwrap()
            }));
        }
        let provisioned: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let unique: std::collections::HashSet<_> = provisioned
            .iter()
            .map(|p| p.worktree_root.clone())
            .collect();
        assert_eq!(unique.len(), 4);
        for p in provisioned {
            assert!(p.worktree_root.is_dir());
            remove_child_worktree(&p.repo_root, &p.worktree_root);
            assert!(!p.worktree_root.exists());
        }
    }

    #[test]
    fn detect_and_remove_worktree_works_with_separate_git_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let git_dir = tmp.path().join("sep-git-dir");
        let repo = tmp.path().join("repo");
        let output = Command::new("git")
            .args([
                "init",
                &format!("--separate-git-dir={}", git_dir.display()),
                &repo.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        run_git(&repo, &["config", "user.email", "test@example.com"]).unwrap();
        run_git(&repo, &["config", "user.name", "Test User"]).unwrap();
        run_git(&repo, &["add", "."]).unwrap();
        run_git(&repo, &["commit", "-m", "initial"]).unwrap();

        let child_dir = tmp.path().join("sessions/sub-sep");
        let provisioned = provision_child_worktree(&repo, &child_dir).unwrap();
        let detected = detect_child_worktree(&child_dir).expect("detect worktree");
        remove_child_worktree(&detected.repo_root, &detected.worktree_root);
        assert!(!provisioned.worktree_root.exists());
        let list = run_git(&repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!list.contains(&provisioned.worktree_root.to_string_lossy().to_string()));
    }
}
