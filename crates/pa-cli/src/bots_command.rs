//! `prime-agent bots github set|clear|status`: the GitHub token that bots
//! use. The token stays on this machine; bots get it through platform
//! header rules, never inside the sandbox.
//!
//! `prime-agent bots relay set|clear`: the relay's registration token,
//! kept in the auth storage like the GitHub token.
//!
//! `prime-agent bots refresh`: upgrade every running bot in place to this
//! binary's prime-agent version, through the daemon.

use std::io::{BufRead, IsTerminal};
use std::path::Path;

use pa_daemon::bots::github;
use pa_types::daemon::DaemonCommand;

use crate::config::get_agent_dir;

const USAGE: &str = "Usage: prime-agent bots refresh | prime-agent bots github <set|clear|status> \
     | prime-agent bots relay <set|clear> | prime-agent bots allow-spawns <bot>";

/// Run the `bots` command; returns the process exit code.
pub fn run_bots_command(args: &[String]) -> i32 {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let agent_dir = get_agent_dir();
    let result = match args.as_slice() {
        ["github", "set"] => set(&agent_dir),
        ["github", "clear"] => clear(&agent_dir),
        ["github", "status"] => {
            status(&agent_dir);
            Ok(())
        }
        ["relay", "set"] => relay_set(&agent_dir),
        ["relay", "clear"] => relay_clear(&agent_dir),
        ["allow-spawns", bot] => allow_spawns(bot),
        ["refresh"] => refresh(false),
        ["refresh", "--json"] => refresh(true),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

fn set(agent_dir: &Path) -> Result<(), String> {
    let token = read_token("Paste a GitHub token (input is hidden): ")?;
    github::store_token(agent_dir, &token).map_err(|error| error.to_string())?;
    println!("Stored the GitHub token for bots. New bots use it.");
    Ok(())
}

fn relay_set(agent_dir: &Path) -> Result<(), String> {
    let token = read_token("Paste the relay token (input is hidden): ")?;
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err("a relay token is one line with no spaces".to_string());
    }
    pa_daemon::bots::manager::store_relay_token(agent_dir, Some(&token))
        .map_err(|error| format!("{error:#}"))?;
    println!("Stored the relay token. The daemon presents it at the next bot wake.");
    Ok(())
}

fn relay_clear(agent_dir: &Path) -> Result<(), String> {
    let stored = pa_daemon::bots::manager::store_relay_token(agent_dir, None)
        .map_err(|error| format!("{error:#}"))?;
    println!(
        "{}",
        if stored {
            "Removed the stored relay token."
        } else {
            "No relay token was stored."
        }
    );
    Ok(())
}

/// One trimmed line from stdin: hidden on a terminal, piped otherwise.
fn read_token(prompt: &str) -> Result<String, String> {
    let token = if std::io::stdin().is_terminal() {
        eprint!("{prompt}");
        read_hidden_line().map_err(|error| error.to_string())?
    } else {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        line
    };
    Ok(token.trim().to_string())
}

/// Read one line from the terminal without echo.
fn read_hidden_line() -> std::io::Result<String> {
    use crossterm::event::{read, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    crossterm::terminal::enable_raw_mode()?;
    let mut line = String::new();
    let read_line = loop {
        match read() {
            Ok(Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press,
                ..
            })) => match code {
                KeyCode::Enter => break Ok(()),
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                    break Err(std::io::Error::other("cancelled"));
                }
                KeyCode::Char(c) => line.push(c),
                KeyCode::Backspace => {
                    line.pop();
                }
                _ => {}
            },
            Ok(Event::Paste(text)) => line.push_str(&text),
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    crossterm::terminal::disable_raw_mode()?;
    eprintln!();
    read_line.map(|()| line)
}

fn clear(agent_dir: &Path) -> Result<(), String> {
    // One critical section with the daemon's GitHub provisioning (the same
    // agent-dir lock): a bot spawn that planned before this clear must not
    // recreate the secrets after it.
    let github_lock = github::lock(agent_dir).map_err(|error| error.to_string())?;
    let stored = github::clear_token(agent_dir).map_err(|error| error.to_string())?;
    println!(
        "{}",
        if stored {
            "Removed the stored GitHub token."
        } else {
            "No GitHub token was stored."
        }
    );
    // Revoke the platform copy too, so running bots lose GitHub access.
    let platform_delete = delete_platform_secrets(agent_dir);
    drop(github_lock);
    match &platform_delete {
        Ok(0) => {}
        Ok(_) => println!("Deleted the bots' GitHub secrets on Prime."),
        Err(error) => {
            eprintln!("Warning: the bots' GitHub secrets on Prime were not deleted: {error:#}");
        }
    }
    if github::gh_cli_token().is_some() {
        println!(
            "The gh CLI login is still present: the next GitHub bot spawn or wake writes it back \
             for every GitHub bot. To revoke, also run `gh auth logout` or delete the GitHub bots."
        );
    }
    // A failed platform delete leaves running bots with GitHub access, so
    // the command fails instead of exiting 0.
    platform_delete
        .map(|_| ())
        .map_err(|error| format!("{error:#}"))
}

fn delete_platform_secrets(agent_dir: &Path) -> anyhow::Result<usize> {
    let (client, owner) = pa_daemon::bots::prime_client(agent_dir)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(github::delete_secrets(&client, agent_dir, &owner))
}

/// Give one running bot the ability to spawn bots without a respawn: the
/// platform rule that injects the owner's sandbox API key, the guest
/// settings and nested context, and the record flag.
fn allow_spawns(bot: &str) -> Result<(), String> {
    // The daemon owns the bots registry: the grant goes through it, so it
    // can never race a daemon write or be overwritten by one.
    use crate::daemon_client::DaemonClient;
    let socket = crate::config::resolve_daemon_socket_path(None);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime
        .block_on(async {
            let mut client = DaemonClient::connect(&socket).map_err(|error| error.to_string())?;
            let response = client
                .request_with_timeout(
                    pa_types::daemon::DaemonCommand::AllowBotSpawns {
                        id: None,
                        bot: bot.to_string(),
                        rest: serde_json::Map::default(),
                    },
                    16 * 60 * 1000,
                )
                .map_err(|error| error.to_string())?;
            if !response.success {
                return Err(response
                    .error
                    .unwrap_or_else(|| "the daemon refused".to_string()));
            }
            Ok(())
        })
        .map_err(|error: String| error)?;
    println!(
        "{bot} may now spawn bots. With this, any code in that bot can call the whole \
         Prime sandbox API as the owner; prefer a dedicated, sandbox-scoped API key."
    );
    Ok(())
}

/// The whole `refresh_bots` pass's wait: the daemon upgrades every running
/// bot concurrently, each inside the manager's own operation budget, so
/// one per-bot budget plus handshake slack bounds the whole pass.
const REFRESH_TIMEOUT_MS: u64 = 120_000 + pa_daemon::bots::OPERATION_BUDGET.as_millis() as u64;
/// The greeting wait, matching the daemon client's own handshake timeout.
const REFRESH_HELLO_TIMEOUT_MS: u64 = 15_000;

/// Why the daemon cannot drive the refresh: it runs another prime-agent
/// version, and it installs its own into the bots, not this binary's.
/// `None` when the daemon's version matches.
fn daemon_version_mismatch(hello: &serde_json::Value, local: &str) -> Option<String> {
    let daemon = hello.get("appVersion").and_then(serde_json::Value::as_str);
    (daemon != Some(local)).then(|| {
        format!(
            "the daemon runs {}; this binary is {}. Restart the daemon \
             (prime-agent shutdown), then run bots refresh again",
            daemon.unwrap_or("an unreported version"),
            local
        )
    })
}

/// The rows whose bot was neither refreshed nor skipped: their count is
/// the command's failure verdict in both output modes.
fn failed_rows(rows: &[serde_json::Value]) -> usize {
    rows.iter()
        .filter(|row| {
            !matches!(
                row.get("outcome").and_then(serde_json::Value::as_str),
                Some("refreshed" | "skipped")
            )
        })
        .count()
}

/// `prime-agent bots refresh`: bring every running bot to this binary's
/// prime-agent version, in place, through the daemon. Boots the daemon
/// when none is listening (an update stops it) and refuses one that runs
/// another version. Bots that do not run are left alone; they install the
/// version on their next wake.
fn refresh(json: bool) -> Result<(), String> {
    let socket_path = crate::config::resolve_daemon_socket_path(None);
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(crate::ensure_daemon_running(&socket_path, &cwd))
        .map_err(|error: anyhow::Error| format!("{error:#}"))?;
    let mut client = crate::daemon_client::DaemonClient::connect(&socket_path)
        .map_err(|error| error.to_string())?;
    let hello = client
        .wait_for_hello(REFRESH_HELLO_TIMEOUT_MS)
        .map_err(|error| error.to_string())?;
    if let Some(mismatch) = daemon_version_mismatch(&hello, crate::config::version()) {
        return Err(mismatch);
    }
    let command = DaemonCommand::RefreshBots {
        id: None,
        rest: serde_json::Map::new(),
    };
    let response = client
        .request_with_timeout(command, REFRESH_TIMEOUT_MS)
        .map_err(|error| error.to_string())?;
    if !response.success {
        let error = response.error.unwrap_or_else(|| response.command.clone());
        return Err(format!("the daemon refused the refresh: {error}"));
    }
    let data = response.data.unwrap_or(serde_json::Value::Null);
    let rows = data
        .get("bots")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Both output modes share one verdict: a failed row fails the command
    // with `--json` too, so automation cannot read a failure as success.
    let failed = failed_rows(&rows);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&data).map_err(|error| error.to_string())?
        );
    } else if rows.is_empty() {
        println!("No running bots.");
    } else {
        for row in &rows {
            let name = row
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("an unnamed bot");
            match row.get("outcome").and_then(serde_json::Value::as_str) {
                Some("refreshed") => {
                    let version = row
                        .get("version")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("an unknown version");
                    println!("Refreshed {name} to {version}.");
                }
                Some("skipped") => {
                    let status = row
                        .get("status")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("no longer running");
                    println!("Skipped {name} ({status}).");
                }
                _ => {
                    let reason = row
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("no reason reported");
                    eprintln!("Warning: {name} was not refreshed: {reason}.");
                }
            }
        }
    }
    match failed {
        0 => Ok(()),
        1 => Err("1 bot was not refreshed".to_string()),
        failed => Err(format!("{failed} bots were not refreshed")),
    }
}

fn status(agent_dir: &Path) {
    let enabled =
        pa_core::settings::SettingsManager::create(agent_dir, agent_dir).get_bots_github();
    println!("bots.github: {}", if enabled { "on" } else { "off" });
    match github::resolve_token(agent_dir) {
        Some((_, source)) => println!("token: {}", source.describe()),
        None => println!("token: none (run `{}`)", github::SET_TOKEN_COMMAND),
    }
    match github::git_identity(agent_dir) {
        Some(identity) => println!("git author: {} <{}>", identity.name, identity.email),
        None => {
            println!("git author: none (set bots.gitIdentity or git config --global user.name)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine reads process env (the Prime credential); the tests that
    /// touch it serialize on one lock.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remove `PRIME_API_KEY` and restore it on drop, so even a failed
    /// assert leaves the environment as it was for the other tests.
    struct ScrubPrimeApiKey(Option<String>);

    impl ScrubPrimeApiKey {
        fn new() -> Self {
            let value = std::env::var("PRIME_API_KEY").ok();
            std::env::remove_var("PRIME_API_KEY");
            Self(value)
        }
    }

    impl Drop for ScrubPrimeApiKey {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("PRIME_API_KEY", value),
                None => std::env::remove_var("PRIME_API_KEY"),
            }
        }
    }

    /// The JSON and human outputs share one verdict: a failed row fails
    /// the command with `--json` too, so automation cannot read a
    /// failure as success.
    #[test]
    fn failed_rows_counts_every_non_refreshed_row() {
        let rows = serde_json::json!([
            { "outcome": "refreshed" },
            { "outcome": "skipped" },
            { "outcome": "failed", "error": "no published release" },
            {},
        ]);
        assert_eq!(failed_rows(rows.as_array().unwrap()), 2);
    }

    /// A daemon that runs another version must not drive the refresh: it
    /// installs its own version into the bots, not this binary's. A
    /// daemon that reports no version cannot be verified either.
    #[test]
    fn a_daemon_of_another_version_is_refused() {
        let hello = serde_json::json!({ "appVersion": "0.10.3-dev-1" });
        assert!(daemon_version_mismatch(&hello, "0.10.3-dev-2").is_some());
        assert_eq!(daemon_version_mismatch(&hello, "0.10.3-dev-1"), None);
        assert!(
            daemon_version_mismatch(&serde_json::json!({}), "0.10.3-dev-1").is_some(),
            "a daemon that reports no version is refused"
        );
    }

    /// A platform delete that fails must fail the `clear`: exiting 0 would
    /// leave running bots with GitHub access.
    #[test]
    fn a_failed_platform_delete_fails_the_clear() {
        let _env = env_lock();
        let _scrub = ScrubPrimeApiKey::new();
        let dir = tempfile::tempdir().unwrap();
        github::store_token(dir.path(), "ghp_test").unwrap();
        // No Prime credential in this agent dir: the platform delete fails.
        let error = clear(dir.path()).expect_err("the clear fails");
        assert!(error.contains("Prime API key"), "{error}");
        // The local removal still happened first.
        assert!(github::stored_token(dir.path()).is_none());
    }
}
