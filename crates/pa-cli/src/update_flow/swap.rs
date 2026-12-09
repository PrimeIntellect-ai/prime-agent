use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ActivationState {
    pub current_target: String,
    pub previous_target: String,
    pub update_id: String,
}

impl ActivationState {
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "{}\n{}\n{}\n",
            self.current_target, self.previous_target, self.update_id
        )
    }
}

/// # Errors
/// Returns an error when the `.activation-state` record cannot be written,
/// made durable, or a launcher repoint fails.
pub fn activate(
    root: &Path,
    current_target: &str,
    candidate_target: &str,
    update_id: &str,
) -> Result<()> {
    let state = ActivationState {
        current_target: current_target.to_string(),
        previous_target: current_target.to_string(),
        update_id: update_id.to_string(),
    };
    let state_path = root.join(".activation-state");
    std::fs::write(&state_path, state.render())
        .with_context(|| format!("write {}", state_path.display()))?;
    std::fs::File::open(&state_path)?.sync_all()?;
    pa_core::update::install::sync_directory(root)?;
    write_launcher(
        root,
        pa_core::update::install::PREVIOUS_LAUNCHER,
        current_target,
    )?;
    write_launcher(
        root,
        pa_core::update::install::CURRENT_LAUNCHER,
        candidate_target,
    )?;
    Ok(())
}

/// # Errors
/// Returns an error when the current launcher repoint fails.
pub fn restore_previous(root: &Path, previous_target: &str) -> Result<()> {
    write_launcher(
        root,
        pa_core::update::install::CURRENT_LAUNCHER,
        previous_target,
    )
}

/// # Errors
/// Returns an error when the `.activation-state` file cannot be removed.
pub fn clear_activation_state(root: &Path) -> Result<()> {
    let path = root.join(".activation-state");
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

fn write_launcher(root: &Path, link: &str, target: &str) -> Result<()> {
    let launcher = root.join("bin").join(link);
    let temporary = launcher.with_extension("swap-tmp");
    let _ = std::fs::remove_file(&temporary);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, &temporary)
            .with_context(|| format!("stage the {link} launcher"))?;
        std::fs::rename(&temporary, &launcher)
            .with_context(|| format!("point the {link} launcher at {target}"))?;
        if let Some(bin) = launcher.parent() {
            pa_core::update::install::sync_directory(bin)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // The staged activation requires unix symlink semantics.
        let _ = target;
        anyhow::bail!("the staged activation requires unix symlink semantics");
    }
}

/// # Errors
/// Returns an error when the launcher symlink cannot be read or is not UTF-8.
pub fn launcher_target(root: &Path, link: &str) -> Result<String> {
    let launcher = root.join("bin").join(link);
    let target =
        std::fs::read_link(&launcher).with_context(|| format!("read the {link} launcher"))?;
    target
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the {link} launcher target is not valid UTF-8"))
}

/// # Errors
/// Returns an error when the reported version differs from `version`, or the
/// `--help` probe fails, times out, or exits nonzero.
pub async fn validate_candidate(exe: &Path, version: &str) -> Result<()> {
    let reported = pa_core::update::download::binary_reported_version(exe).await?;
    if reported != version {
        anyhow::bail!("the staged binary reports version {reported:?}, expected {version:?}");
    }
    probe(exe, &["--help"], PROBE_TIMEOUT).await?;
    Ok(())
}

async fn probe(exe: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let output = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(exe)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| anyhow!("{} {:?} timed out", exe.display(), args))?
    .with_context(|| format!("run {} {:?}", exe.display(), args))?;
    if !output.status.success() {
        anyhow::bail!("{} {:?} exited with {output:?}", exe.display(), args);
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn managed_root(dir: &Path) -> PathBuf {
        let root = dir.join("install-root");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("releases").join("0.1.0-linux-x64-0")).unwrap();
        std::fs::create_dir_all(root.join("releases").join("0.2.0-linux-x64-0")).unwrap();
        std::fs::write(root.join(".managed"), "prime-agent-native-v1").unwrap();
        std::os::unix::fs::symlink(
            "../releases/0.1.0-linux-x64-0/prime-agent",
            root.join("bin").join("prime-agent"),
        )
        .unwrap();
        root
    }

    #[test]
    fn activation_moves_previous_and_points_current() {
        let dir = tempfile::tempdir().unwrap();
        let root = managed_root(dir.path());
        activate(
            &root,
            "../releases/0.1.0-linux-x64-0/prime-agent",
            "../releases/0.2.0-linux-x64-0/prime-agent",
            "u1",
        )
        .unwrap();
        assert_eq!(
            launcher_target(&root, "prime-agent").unwrap(),
            "../releases/0.2.0-linux-x64-0/prime-agent"
        );
        assert_eq!(
            launcher_target(&root, "previous").unwrap(),
            "../releases/0.1.0-linux-x64-0/prime-agent"
        );
        let state = std::fs::read_to_string(root.join(".activation-state")).unwrap();
        assert!(state.starts_with("../releases/0.1.0-linux-x64-0/prime-agent\n"));
        assert!(state.ends_with("u1\n"));
        restore_previous(&root, "../releases/0.1.0-linux-x64-0/prime-agent").unwrap();
        assert_eq!(
            launcher_target(&root, "prime-agent").unwrap(),
            "../releases/0.1.0-linux-x64-0/prime-agent"
        );
        clear_activation_state(&root).unwrap();
        assert!(!root.join(".activation-state").exists());
    }

    #[tokio::test]
    async fn the_candidate_probe_reports_stdout_and_failures() {
        let ok = probe(Path::new("/bin/sh"), &["-c", "true"], PROBE_TIMEOUT)
            .await
            .unwrap();
        assert!(ok.is_empty());
        assert!(
            probe(Path::new("/bin/sh"), &["-c", "exit 3"], PROBE_TIMEOUT)
                .await
                .is_err()
        );
    }
}
