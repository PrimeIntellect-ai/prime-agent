use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};

pub const AGENT_DIR_ENV: &str = "PRIME_AGENT_CODING_AGENT_DIR";
pub const SESSION_DIR_ENV: &str = "PRIME_AGENT_SESSION_DIR";
pub const CONFIG_DIR_NAME: &str = ".prime/agent";

/// # Errors
pub fn home_dir() -> Result<PathBuf> {
    pa_types::platform::home_dir()
        .ok_or_else(|| anyhow!("home directory not found: set HOME (or USERPROFILE on Windows)"))
}

/// # Errors
pub fn expand_tilde(path: &str) -> Result<PathBuf> {
    if let Some(rest) = path.strip_prefix("~/") {
        Ok(home_dir()?.join(rest))
    } else if path == "~" {
        home_dir()
    } else {
        Ok(PathBuf::from(path))
    }
}

/// # Errors
pub fn agent_dir() -> Result<PathBuf> {
    match std::env::var_os(AGENT_DIR_ENV) {
        Some(dir) if !dir.is_empty() => expand_tilde(&dir.to_string_lossy()),
        _ => Ok(home_dir()?.join(CONFIG_DIR_NAME)),
    }
}

/// # Errors
pub fn sessions_dir(agent_dir: &Path) -> Result<PathBuf> {
    match std::env::var_os(SESSION_DIR_ENV) {
        Some(dir) if !dir.is_empty() => expand_tilde(&dir.to_string_lossy()),
        _ => Ok(agent_dir.join("sessions")),
    }
}

#[must_use]
pub fn logs_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("logs")
}

/// # Errors
pub fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let _ = pa_core::platform::perms::restrict_dir(path);
    Ok(())
}

#[must_use]
pub fn hash_key(input: &str, chars: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().fold(String::new(), |mut key, b| {
        use std::fmt::Write;
        write!(key, "{b:02x}").expect("write to String");
        key
    })[..chars]
        .to_string()
}

#[must_use]
pub fn daemon_log_path(socket_path: &Path, agent_dir: &Path) -> PathBuf {
    let normalized = socket_path.to_string_lossy().to_string();
    let base = socket_path.file_name().map_or_else(
        || "daemon.sock".to_string(),
        |n| n.to_string_lossy().to_string(),
    );
    logs_dir(agent_dir).join(format!("{base}.{}.log", hash_key(&normalized, 8)))
}

pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
}

impl RotatingLog {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        RotatingLog {
            path,
            max_bytes: 5 * 1024 * 1024,
        }
    }

    pub fn append(&self, line: &str) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let Ok(mut file) = options.open(&self.path) else {
            return;
        };
        let payload = format!("{line}\n");
        if let Ok(metadata) = file.metadata() {
            if metadata.len() + payload.len() as u64 > self.max_bytes {
                drop(file);
                let rotated = self.path.with_extension("log.1");
                let _ = std::fs::rename(&self.path, &rotated);
                match options.open(&self.path) {
                    Ok(reopened) => file = reopened,
                    Err(_) => return,
                }
            }
        }
        let _ = file.write_all(payload.as_bytes());
    }
}

use std::io::Write as _;

#[must_use]
pub fn mtime_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    SystemTime::now().duration_since(modified).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_path_hashes_socket() {
        let path = daemon_log_path(
            Path::new("/tmp/prime-agent-1/daemon.sock"),
            Path::new("/ad"),
        );
        assert!(path.starts_with("/ad/logs"));
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("daemon.sock."));
        let other = daemon_log_path(
            Path::new("/tmp/prime-agent-2/daemon.sock"),
            Path::new("/ad"),
        );
        assert_ne!(path, other);
    }
}
