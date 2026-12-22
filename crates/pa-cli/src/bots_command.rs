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
     | prime-agent bots relay <set|clear> | prime-agent bots allow-spawns <bot> \
     | prime-agent bots harness-queue <list [bot] | approve <bot> <id> | reject <bot> <id>>";

/// `text` with terminal control characters (C0, DEL, C1) replaced by `?`:
/// bot names, versions, and errors come from guests, so a hostile string
/// cannot inject escape sequences into the terminal.
fn scrub(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_ascii_control() || matches!(u32::from(character), 0x80..=0x9F) {
                '?'
            } else {
                character
            }
        })
        .collect()
}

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
        ["allow-spawns", bot] => allow_spawns(&agent_dir, bot),
        ["refresh"] => refresh(false),
        ["refresh", "--json"] => refresh(true),
        ["harness-queue"] | ["harness-queue", "list"] => harness_queue_list(&agent_dir, None),
        ["harness-queue", "list", bot] => harness_queue_list(&agent_dir, Some(bot)),
        ["harness-queue", "approve", bot, id] => harness_queue_review(&agent_dir, bot, id, true),
        ["harness-queue", "reject", bot, id] => harness_queue_review(&agent_dir, bot, id, false),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            // Errors can quote guest-controlled ids, names, and titles,
            // so they are scrubbed like every other displayed string.
            eprintln!("Error: {}", scrub(&error));
            1
        }
    }
}

/// How much of a queued entry's content the list shows inline. The full
/// entry stays in the queue file the listing names.
const QUEUE_PREVIEW_CHARS: usize = 200;

/// `prime-agent bots harness-queue list`: every bot's quarantined
/// harness proposals, or one bot's. The entries are inactive: they wait
/// in the queue, never in the owner's harness state.
fn harness_queue_list(agent_dir: &Path, bot: Option<&str>) -> Result<(), String> {
    let mut queues = pa_daemon::bots::harness_sync::list_pending_harness(agent_dir)
        .map_err(|error| format!("{error:#}"))?;
    if let Some(bot) = bot {
        queues.retain(|(_, items)| {
            items
                .iter()
                .any(|item| item.bot_id == bot || item.bot_name == bot)
        });
    }
    if queues.is_empty() {
        println!("No pending harness entries.");
        return Ok(());
    }
    for (path, items) in queues {
        println!(
            "{} ({} entries)",
            scrub(&path.display().to_string()),
            items.len()
        );
        for item in items {
            for line in pending_item_lines(&item) {
                println!("{line}");
            }
        }
    }
    println!(
        "Approve one with `prime-agent bots harness-queue approve <bot> <id>`, or reject it with \
         `prime-agent bots harness-queue reject <bot> <id>`."
    );
    Ok(())
}

/// One queued item's display lines, with every guest-controlled string
/// scrubbed: ids, titles, bot names, and previews come from a bot.
fn pending_item_lines(item: &pa_daemon::bots::harness_sync::PendingHarnessItem) -> Vec<String> {
    let preview: String = item
        .entry
        .content
        .chars()
        .take(QUEUE_PREVIEW_CHARS)
        .collect();
    let ellipsis = if item.entry.content.chars().count() > QUEUE_PREVIEW_CHARS {
        "..."
    } else {
        ""
    };
    vec![
        format!(
            "  [{}] {} — {} (from {}, updated {})",
            kind_name(item.kind),
            scrub(&item.id),
            scrub(&item.entry.title),
            scrub(&item.bot_name),
            scrub(&item.updated_at)
        ),
        format!("    {}{}", scrub(&preview), ellipsis),
    ]
}

/// The review result line, with the same scrubbing.
fn review_message(
    item: &pa_daemon::bots::harness_sync::PendingHarnessItem,
    approve: bool,
) -> String {
    if approve {
        format!(
            "Approved the [{}] entry {} from {}: it is now in the global harness.",
            kind_name(item.kind),
            scrub(&item.id),
            scrub(&item.bot_name)
        )
    } else {
        format!(
            "Rejected the [{}] entry {} from {}: the same unchanged revision will not be \
             queued again.",
            kind_name(item.kind),
            scrub(&item.id),
            scrub(&item.bot_name)
        )
    }
}

/// `prime-agent bots harness-queue approve|reject <bot> <id>`: promote
/// one queued entry into the global harness state, or drop it and
/// dismiss that revision.
fn harness_queue_review(
    agent_dir: &Path,
    bot: &str,
    id: &str,
    approve: bool,
) -> Result<(), String> {
    let item = if approve {
        pa_daemon::bots::harness_sync::approve_pending_harness(agent_dir, bot, id)
    } else {
        pa_daemon::bots::harness_sync::reject_pending_harness(agent_dir, bot, id)
    }
    .map_err(|error| format!("{error:#}"))?;
    println!("{}", review_message(&item, approve));
    Ok(())
}

/// One entry kind's name, as the review commands print it.
fn kind_name(kind: pa_core::refinement::RefinementKind) -> &'static str {
    match kind {
        pa_core::refinement::RefinementKind::Prompt => "prompt",
        pa_core::refinement::RefinementKind::Memory => "memory",
        pa_core::refinement::RefinementKind::Skill => "skill",
        pa_core::refinement::RefinementKind::Subagent => "subagent",
        pa_core::refinement::RefinementKind::Factory => "factory",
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

const ALLOW_SPAWNS_TIMEOUT_MS: u64 = 15 * 60 * 1000;

/// The success line for `bots allow-spawns`. The bot name comes from
/// the daemon or the registry, both guest-influenced, so it is
/// scrubbed like every other displayed string.
fn allow_spawns_success(name: &str) -> String {
    format!(
        "{} may now spawn bots. Any code in that bot calls the Prime sandbox API \
         with the scoped prime-bots key only (PRIME_AGENT_BOTS_API_KEY or an auth.json \
         \"prime-bots\" entry); without one, the bot holds no Prime API key.",
        scrub(name)
    )
}

/// Give one running bot the ability to spawn bots without a respawn: the
/// platform rule that injects the scoped prime-bots API key, the guest
/// settings and nested context, and the record flag. The daemon owns the
/// bots registry, so the grant rides it when one runs; without a daemon,
/// the CLI falls back to the registry directly.
fn allow_spawns(agent_dir: &Path, bot: &str) -> Result<(), String> {
    if let Some(name) = allow_spawns_via_daemon(bot)? {
        println!("{}", allow_spawns_success(&name));
        return Ok(());
    }
    allow_spawns_offline(agent_dir, bot)
}

fn allow_spawns_via_daemon(bot: &str) -> Result<Option<String>, String> {
    let socket = crate::config::resolve_daemon_socket_path(None);
    let Ok(mut client) = crate::daemon_client::DaemonClient::connect(&socket) else {
        return Ok(None);
    };
    let response = client
        .request_with_timeout(
            pa_types::daemon::DaemonCommand::AllowBotSpawns {
                id: None,
                bot: bot.to_string(),
                rest: serde_json::Map::default(),
            },
            ALLOW_SPAWNS_TIMEOUT_MS,
        )
        .map_err(|error| format!("{error:#}"))?;
    if !response.success {
        let error = response
            .error
            .unwrap_or_else(|| "the daemon refused the change".to_string());
        return Err(error);
    }
    let name = response
        .data
        .as_ref()
        .and_then(|data| data.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(bot)
        .to_string();
    Ok(Some(name))
}

fn allow_spawns_offline(agent_dir: &Path, bot: &str) -> Result<(), String> {
    let manager = pa_daemon::bots::manager_for(agent_dir).map_err(|error| error.to_string())?;
    let record = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(async {
            let found = manager
                .list()
                .into_iter()
                .find(|record| record.bot_id == bot)
                .or_else(|| {
                    let named: Vec<_> = manager
                        .list()
                        .into_iter()
                        .filter(|record| record.name == bot)
                        .collect();
                    (named.len() == 1).then(|| named[0].clone())
                });
            let Some(found) = found else {
                return Err(anyhow::anyhow!("No bot named {bot:?}."));
            };
            manager
                .allow_spawns(&found.bot_id)
                .await
                .map(|record| record.name)
        })
        .map_err(|error: anyhow::Error| format!("{error:#}"))?;
    println!("{}", allow_spawns_success(&record));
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
            let name = scrub(
                row.get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("an unnamed bot"),
            );
            match row.get("outcome").and_then(serde_json::Value::as_str) {
                Some("refreshed") => {
                    let version = scrub(
                        row.get("version")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("an unknown version"),
                    );
                    println!("Refreshed {name} to {version}.");
                }
                Some("skipped") => {
                    let status = scrub(
                        row.get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("no longer running"),
                    );
                    println!("Skipped {name} ({status}).");
                }
                _ => {
                    let reason = scrub(
                        row.get("error")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("no reason reported"),
                    );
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
        Some(identity) => println!(
            "git author: {} <{}>",
            scrub(&identity.name),
            scrub(&identity.email)
        ),
        None => {
            println!("git author: none (set bots.gitIdentity or git config --global user.name)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_output_is_scrubbed_of_terminal_control_characters() {
        let name = "bot\u{1b}[2Jevil\u{7}";
        assert_eq!(scrub(name), "bot?[2Jevil?");
        assert!(!scrub(name).chars().any(char::is_control));
        // C1 control characters go too.
        assert_eq!(scrub("a\u{9b}b"), "a?b");
    }

    /// Raw CSI and OSC-52 payloads in a bot name never reach the
    /// terminal through the allow-spawns success line.
    #[test]
    fn allow_spawns_success_scrubs_csi_and_osc52_payloads() {
        let csi = "\u{1b}[31mred\u{1b}[0m";
        let osc52 = "\u{1b}]52;c;aGVsbG8=\u{07}";
        let message = allow_spawns_success(&format!("bot{csi}{osc52}"));
        assert!(!message.contains('\u{1b}'), "{message:?}");
        assert!(!message.contains('\u{7}'), "{message:?}");
        assert!(message.contains("bot?"), "{message:?}");
        assert!(
            !message.chars().any(|character| character.is_ascii_control()
                || matches!(u32::from(character), 0x80..=0x9F)),
            "a control character survived: {message:?}"
        );
    }

    fn hostile_item() -> pa_daemon::bots::harness_sync::PendingHarnessItem {
        use pa_core::refinement::{HarnessEntry, HarnessScope, RefinementKind};
        let csi = "\u{1b}[31mred\u{1b}[0m";
        let osc52 = "\u{1b}]52;c;aGVsbG8=\u{07}";
        let mut entry = HarnessEntry {
            id: format!("id-{csi}"),
            kind: RefinementKind::Prompt,
            title: format!("title-{osc52}"),
            content: format!("{csi}{osc52}hostile preview"),
            path: format!("path-{csi}"),
            scope: Some(HarnessScope::Global),
            reference: serde_json::Map::default(),
            arguments: serde_json::Map::default(),
            metadata: serde_json::Map::default(),
            source: "refine".to_string(),
            created_at: "2026-12-09T00:00:00.000Z".to_string(),
            updated_at: "2026-12-09T00:00:00.000Z".to_string(),
            version: 1,
        };
        entry.metadata.insert(
            "source_bot_id".to_string(),
            serde_json::json!(format!("bot-{csi}")),
        );
        pa_daemon::bots::harness_sync::PendingHarnessItem {
            kind: RefinementKind::Prompt,
            id: format!("queued-{osc52}"),
            entry,
            content_sha256: "0".repeat(64),
            bot_id: format!("bot-{csi}"),
            bot_name: format!("name-{csi}"),
            first_seen_at: csi.to_string(),
            updated_at: osc52.to_string(),
        }
    }

    /// Raw CSI and OSC-52 payloads in a queued item never reach the
    /// terminal: no ESC, BEL, C0, or C1 control character survives the
    /// formatting.
    #[test]
    fn harness_queue_output_scrubs_csi_and_osc52_payloads() {
        let item = hostile_item();
        let lines = pending_item_lines(&item);
        assert_eq!(lines.len(), 2);
        let formatted = lines.join("\n");
        assert!(formatted.contains("queued-?"), "{formatted}");
        for text in lines
            .iter()
            .chain([&review_message(&item, true), &review_message(&item, false)])
        {
            assert!(
                !text.chars().any(|character| character.is_ascii_control()
                    || matches!(u32::from(character), 0x80..=0x9F)),
                "a control character survived: {text:?}"
            );
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(!text.contains('\u{7}'), "{text:?}");
        }
        // The scrubbed lines still name the entry, so the owner can act.
        assert!(formatted.contains("[prompt]"), "{formatted}");
    }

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

    #[cfg(unix)]
    struct SetEnv {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl SetEnv {
        fn new(key: &'static str, value: &std::path::Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for SetEnv {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// `bots harness-queue list` on a fresh agent dir prints nothing
    /// pending and exits 0.
    #[cfg(unix)]
    #[test]
    fn harness_queue_list_on_a_fresh_agent_dir_is_empty() {
        let _env = env_lock();
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let _agent = SetEnv::new("PRIME_AGENT_CODING_AGENT_DIR", &agent);
        let code = run_bots_command(&["harness-queue".to_string(), "list".to_string()]);
        assert_eq!(code, 0);
    }

    /// `bots harness-queue approve` of an unknown bot fails with exit 1:
    /// a review command must never exit 0 without acting.
    #[cfg(unix)]
    #[test]
    fn harness_queue_approve_of_an_unknown_bot_fails() {
        let _env = env_lock();
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let _agent = SetEnv::new("PRIME_AGENT_CODING_AGENT_DIR", &agent);
        let code = run_bots_command(&[
            "harness-queue".to_string(),
            "approve".to_string(),
            "no-such-bot".to_string(),
            "no-such-id".to_string(),
        ]);
        assert_eq!(code, 1);
    }

    #[cfg(unix)]
    #[test]
    fn allow_spawns_rides_a_running_daemon() {
        let _env = env_lock();
        let _scrub = ScrubPrimeApiKey::new();
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        let socket = home.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let recorded = std::sync::Arc::clone(&seen);
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            writer
                .write_all(
                    b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n",
                )
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let envelope: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            *recorded.lock().unwrap() = Some(envelope["command"].clone());
            let reply = serde_json::json!({
                "type": "response",
                "id": envelope["id"].clone(),
                "command": "allow_bot_spawns",
                "success": true,
                "data": { "botId": "bot-a", "name": "bot-a", "spawnsBots": true },
            });
            writer
                .write_all((reply.to_string() + "\n").as_bytes())
                .unwrap();
        });
        let _agent = SetEnv::new("PRIME_AGENT_CODING_AGENT_DIR", &agent);
        let _socket = SetEnv::new("PRIME_AGENT_DAEMON_SOCKET", &socket);
        let code = run_bots_command(&["allow-spawns".to_string(), "bot-a".to_string()]);
        assert_eq!(code, 0, "the CLI rode the daemon");
        server.join().expect("the daemon answered");
        let command = seen
            .lock()
            .unwrap()
            .clone()
            .expect("the daemon saw the command");
        assert_eq!(command["type"], "allow_bot_spawns");
        assert_eq!(command["bot"], "bot-a");
    }
}
