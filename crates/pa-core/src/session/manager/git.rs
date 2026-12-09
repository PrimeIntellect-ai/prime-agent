use std::process::Stdio;

use super::{GitContext, Path};

#[must_use]
pub fn capture_git_context(cwd: &Path) -> Option<GitContext> {
    let probes: [&[&str]; 3] = [
        &["rev-parse", "HEAD"],
        &["branch", "--show-current"],
        &["remote", "get-url", "origin"],
    ];
    let children = probes.map(|args| {
        std::process::Command::new("git")
            .arg("--no-optional-locks")
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    });
    let [commit, branch, remote] = children.map(|child| {
        child?
            .wait_with_output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|stdout| stdout.trim().to_string())
            .filter(|value| !value.is_empty())
    });
    if commit.is_none() && branch.is_none() && remote.is_none() {
        return None;
    }
    Some(GitContext {
        repo_url: remote.map(|url| {
            crate::packages::parse_git_url(&url)
                .map(|source| source.repo)
                .unwrap_or(url)
        }),
        commit,
        branch,
    })
}
