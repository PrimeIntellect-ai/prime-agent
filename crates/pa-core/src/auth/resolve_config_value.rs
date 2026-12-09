use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;

static COMMAND_RESULT_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

pub fn resolve_config_value(config: &str) -> Option<String> {
    if let Some(command) = config.strip_prefix('!') {
        return execute_command(config, command);
    }
    resolve_env_or_literal(config)
}

pub fn resolve_config_value_uncached(config: &str) -> Option<String> {
    if let Some(command) = config.strip_prefix('!') {
        return run_command(command).ok().flatten();
    }
    resolve_env_or_literal(config)
}

fn resolve_env_or_literal(config: &str) -> Option<String> {
    match std::env::var(config) {
        Ok(value) if !value.is_empty() => Some(value),
        Ok(_) => None,
        Err(_) => Some(config.to_string()),
    }
}

fn execute_command(cache_key: &str, command: &str) -> Option<String> {
    let mut cache = COMMAND_RESULT_CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(cached) = cache.get(cache_key) {
        return Some(cached.clone());
    }
    let value = run_command(command).ok().flatten();
    if let Some(value) = &value {
        cache.insert(cache_key.to_string(), value.clone());
    }
    value
}

fn run_command(command: &str) -> Result<Option<String>> {
    let output = hidden_spawn(command)?;
    let Some(output) = output else {
        return Ok(None);
    };
    if !output.status.success() {
        return Ok(None);
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!value.is_empty()).then_some(value))
}

#[cfg(unix)]
fn hidden_spawn(command: &str) -> Result<Option<std::process::Output>> {
    use std::process::{Command, Stdio};
    let output = Command::new("bash")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    Ok(Some(output))
}

#[cfg(windows)]
fn hidden_spawn(command: &str) -> Result<Option<std::process::Output>> {
    use std::process::{Command, Stdio};
    if let Ok(config) = crate::platform::get_shell_config(None) {
        match Command::new(&config.shell)
            .args(&config.args)
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            Ok(output) => return Ok(Some(output)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(None),
        }
    }
    let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
    let output = Command::new(comspec)
        .args(["/d", "/s", "/c"])
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    Ok(Some(output))
}

#[cfg(not(any(unix, windows)))]
fn hidden_spawn(_command: &str) -> Result<Option<std::process::Output>> {
    anyhow::bail!("config value command execution is not implemented on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_or_literal_semantics() {
        let key = "PA_TEST_DEFINITELY_UNSET_VAR";
        assert_eq!(resolve_env_or_literal(key), Some(key.to_string()));
    }

    #[test]
    fn command_resolution_and_cache() {
        let value = resolve_config_value("!echo resolved-value");
        assert_eq!(value.as_deref(), Some("resolved-value"));
        assert_eq!(
            resolve_config_value("!echo resolved-value").as_deref(),
            Some("resolved-value")
        );

        let counter = std::env::temp_dir().join(format!("pa-resolve-retry-{}", std::process::id()));
        let _ = std::fs::remove_file(&counter);
        let command = format!("echo x >> {} ; exit 1", counter.display());
        for _ in 0..3 {
            assert_eq!(resolve_config_value(&format!("!{command}")), None);
        }
        let runs = std::fs::read_to_string(&counter).map_or(0, |text| text.lines().count());
        let _ = std::fs::remove_file(&counter);
        assert_eq!(runs, 3, "failed commands are re-run on each lookup");
    }
}
