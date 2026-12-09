use std::path::PathBuf;

pub const APP_NAME: &str = "prime-agent";

pub const CONFIG_DIR_NAME: &str = ".prime/agent";

pub const ENV_AGENT_DIR: &str = "PRIME_AGENT_CODING_AGENT_DIR";

pub const ENV_SESSION_DIR: &str = "PRIME_AGENT_SESSION_DIR";

pub const ENV_DAEMON_SOCKET: &str = "PRIME_AGENT_DAEMON_SOCKET";

pub const ENV_A2A_TOKEN: &str = "PRIME_AGENT_A2A_TOKEN";

pub fn resolve_daemon_socket_path(daemon_socket: Option<&str>) -> PathBuf {
    daemon_socket
        .map(expand_tilde_path)
        .or_else(|| {
            std::env::var_os(ENV_DAEMON_SOCKET)
                .filter(|value| !value.is_empty())
                .as_deref()
                .map(expand_tilde_path_os)
        })
        .unwrap_or_else(pa_daemon::socket::default_daemon_socket_path)
}

pub fn expand_tilde_path_os(value: &std::ffi::OsStr) -> PathBuf {
    if value.to_str().is_some_and(|path| path.starts_with('~')) {
        return expand_tilde_path(&value.to_string_lossy());
    }
    PathBuf::from(value)
}

pub const ENV_LEGACY_SESSION_DIR: &str = "PRIME_AGENT_CODING_AGENT_SESSION_DIR";

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| match packaged_manifest_version() {
        Some(version) => version,
        None => crate::config::VERSION.to_string(),
    })
}

fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("PI_PACKAGE_DIR") {
        if !env_dir.is_empty() {
            return expand_tilde_path(&env_dir);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| pa_core::packages::exe_dir_of(&exe))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn packaged_manifest_version() -> Option<String> {
    let manifest = std::fs::read_to_string(package_dir().join("package.json")).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let version = parsed.get("version")?.as_str()?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

pub const ENV_OFFLINE: &str = "PI_OFFLINE";

pub const ENV_STARTUP_BENCHMARK: &str = "PI_STARTUP_BENCHMARK";

pub fn expand_tilde_path(path: &str) -> PathBuf {
    let Some(home) = pa_types::platform::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    #[cfg(windows)]
    if let Some(rest) = path.strip_prefix("~\\") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

pub fn get_agent_dir() -> PathBuf {
    match std::env::var(ENV_AGENT_DIR) {
        Ok(dir) if !dir.is_empty() => expand_tilde_path(&dir),
        _ => pa_types::platform::home_dir()
            .expect("HOME or PRIME_AGENT_CODING_AGENT_DIR is required for agent settings")
            .join(CONFIG_DIR_NAME),
    }
}

pub fn require_agent_dir() -> Result<(), String> {
    if std::env::var(ENV_AGENT_DIR).is_ok_and(|dir| !dir.is_empty())
        || pa_types::platform::home_dir().is_some()
    {
        Ok(())
    } else {
        Err(format!(
            "HOME or {ENV_AGENT_DIR} is required for agent settings"
        ))
    }
}

pub fn get_session_dir_env_override() -> Option<PathBuf> {
    std::env::var(ENV_SESSION_DIR)
        .ok()
        .or_else(|| std::env::var(ENV_LEGACY_SESSION_DIR).ok())
        .filter(|value| !value.is_empty())
        .map(|value| expand_tilde_path(&value))
}

pub fn is_truthy_env_flag(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(value) => {
            let lower = value.to_ascii_lowercase();
            value == "1" || lower == "true" || lower == "yes"
        }
    }
}

#[cfg(test)]
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_socket_resolution_prefers_flag_then_env_then_default() {
        let default = pa_daemon::socket::default_daemon_socket_path();
        std::env::set_var(ENV_DAEMON_SOCKET, "/tmp/rust-launcher.sock");
        assert_eq!(
            resolve_daemon_socket_path(None),
            PathBuf::from("/tmp/rust-launcher.sock")
        );
        assert_eq!(
            resolve_daemon_socket_path(Some("/tmp/flag.sock")),
            PathBuf::from("/tmp/flag.sock")
        );
        std::env::remove_var(ENV_DAEMON_SOCKET);
        assert_eq!(resolve_daemon_socket_path(None), default);
    }

    #[test]
    fn expands_tilde() {
        let _env = env_lock();
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(expand_tilde_path("~"), PathBuf::from("/home/tester"));
        assert_eq!(
            expand_tilde_path("~/sessions"),
            PathBuf::from("/home/tester/sessions")
        );
        assert_eq!(expand_tilde_path("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde_path("~foo"), PathBuf::from("~foo"));
    }

    #[test]
    #[cfg(windows)]
    fn expands_the_win32_backslash_tilde() {
        let _env = env_lock();
        std::env::remove_var("HOME");
        std::env::set_var("USERPROFILE", r"C:\Users\tester");
        assert_eq!(
            expand_tilde_path(r"~\sessions"),
            PathBuf::from(r"C:\Users\tester\sessions")
        );
        assert_eq!(
            expand_tilde_path(r"~\deep\dir"),
            PathBuf::from(r"C:\Users\tester\deep\dir")
        );
        std::env::remove_var("USERPROFILE");
    }
}
