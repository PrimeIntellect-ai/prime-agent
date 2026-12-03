//! The nested-spawn context: what a bot that may spawn bots knows.
//!
//! The owner's daemon provisions a platform header rule that injects its
//! sandbox API key on the sandbox API host into the bot's sandbox (the key
//! value never enters the VM), and writes this context into the guest's
//! agent dir as `bots/nested.json`. The guest reads the file fresh at every
//! use, so `prime-agent bots allow-spawns` can add it to a running bot. A
//! bot without the file may not spawn bots: its `rlm.spawn(target =
//! "sandbox")` fails fast instead of calling the platform without a key.
//! The sandbox API header rule itself is not what this file gates: every
//! properly spawned bot carries it, and a bot's children inherit it at any
//! depth. Only the spawn permission is decided here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One bot's nested-spawn context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedContext {
    /// This bot's id.
    pub bot_id: String,
    /// The owner's durable session id: the bot's children carry its owner
    /// label, so the owner's bot list and `bots.maxBots` count them.
    pub owner_session_id: String,
    /// `bots.maxBots` from the owner's settings.
    pub max_bots: usize,
    /// `bots.maxCpu` from the owner's settings: the guest enforces it on
    /// its own spawns, so an owner's cap bounds the whole bot tree.
    #[serde(default = "default_max_cpu")]
    pub max_cpu: u32,
    /// `bots.maxMemoryGb` from the owner's settings, carried for the same
    /// reason as `max_cpu`.
    #[serde(default = "default_max_memory_gb")]
    pub max_memory_gb: u32,
    /// The sandbox's header rules, which the bot's children inherit minus
    /// the per-bot pause relay rules.
    #[serde(default)]
    pub network_rules: BTreeMap<String, pa_sandbox::HeaderRule>,
}

/// The `max_cpu` an older context file carries: the setting's default.
fn default_max_cpu() -> u32 {
    pa_core::settings::DEFAULT_BOTS_MAX_CPU
}

/// The `max_memory_gb` an older context file carries: the setting's
/// default.
fn default_max_memory_gb() -> u32 {
    pa_core::settings::DEFAULT_BOTS_MAX_MEMORY_GB
}

impl NestedContext {
    /// The context file under `agent_dir`.
    #[must_use]
    pub fn path_in(agent_dir: &Path) -> PathBuf {
        agent_dir.join("bots").join("nested.json")
    }

    /// The context of the daemon running in `agent_dir`; `None` when it is
    /// not a bot that may spawn bots. A malformed file reads as absent (with
    /// a warning), so a torn write cannot wedge the spawn gate.
    #[must_use]
    pub fn read(agent_dir: &Path) -> Option<Self> {
        let path = Self::path_in(agent_dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bots: could not read {}: {error}",
                    path.display()
                );
                return None;
            }
        };
        match serde_json::from_str(&text) {
            Ok(context) => Some(context),
            Err(error) => {
                eprintln!(
                    "pa-daemon: bots: could not parse {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    /// The rules the bot's children get: its own rules minus the per-bot
    /// pause relay rules (each child gets its own pause token, never its
    /// parent's). The sandbox API rule stays, so a child's `prime` calls
    /// carry the same platform-injected key at any depth.
    #[must_use]
    pub fn child_rules(&self) -> BTreeMap<String, pa_sandbox::HeaderRule> {
        self.network_rules
            .iter()
            .filter(|(_, rule)| {
                !rule
                    .headers
                    .values()
                    .any(|value| value.contains(super::PAUSE_SECRET_MARK))
            })
            .map(|(host, rule)| (host.clone(), rule.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(secret: &str) -> pa_sandbox::HeaderRule {
        pa_sandbox::HeaderRule {
            headers: BTreeMap::from([("Authorization".to_string(), secret.to_string())]),
        }
    }

    fn context() -> NestedContext {
        NestedContext {
            bot_id: "bot-a".into(),
            owner_session_id: "owner-1".into(),
            max_bots: 10,
            max_cpu: 16,
            max_memory_gb: 32,
            network_rules: BTreeMap::from([
                (
                    super::super::credentials::sandbox_api_host(),
                    rule("sandbox-api"),
                ),
                ("api.example.com".into(), rule("example")),
                (
                    "relay.example.com".into(),
                    rule("Bearer ${prime.secrets.PRIME_AGENT_BOT_PAUSE_AA}"),
                ),
            ]),
        }
    }

    #[test]
    fn a_child_keeps_the_sandbox_api_rule_but_not_the_pause_one() {
        let rules = context().child_rules();
        assert!(rules.contains_key("api.example.com"));
        assert!(rules.contains_key(&super::super::credentials::sandbox_api_host()));
        assert!(!rules.contains_key("relay.example.com"));
        assert!(rules.values().all(|rule| !rule
            .headers
            .values()
            .any(|value| value.contains(super::super::PAUSE_SECRET_MARK))));
    }

    #[test]
    fn a_context_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(NestedContext::read(dir.path()).is_none());
        let path = NestedContext::path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&context()).unwrap()).unwrap();
        assert_eq!(NestedContext::read(dir.path()), Some(context()));
    }

    #[test]
    fn an_older_context_file_with_a_depth_field_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = NestedContext::path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let older = serde_json::to_string(&context())
            .unwrap()
            .replace("{\"botId\"", "{\"depth\":1,\"botId\"");
        std::fs::write(&path, older).unwrap();
        assert_eq!(NestedContext::read(dir.path()), Some(context()));
    }

    #[test]
    fn a_torn_file_reads_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = NestedContext::path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ torn").unwrap();
        assert!(NestedContext::read(dir.path()).is_none());
    }
}
