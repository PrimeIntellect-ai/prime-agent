//! The nested-spawn context: what a bot that may spawn bots knows.
//!
//! The owner's daemon writes this context into the guest's agent dir as
//! `bots/nested.json`. It is a capability indicator, never authority: the
//! guest may rewrite the file at will, and the spawns and deletes it asks
//! for go through the host broker (`nested_broker.rs`), which reads every
//! limit, label, and network rule from the host's own registry and
//! settings. A bot without the file may not spawn bots: its
//! `rlm.spawn(target = "sandbox")` fails fast instead of calling the
//! platform without a key.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The context a `bots=true` bot's sandbox carries in its guest-writable
/// `bots/nested.json`. It is a capability indicator, never authority: the
/// guest may rewrite this file at will, and nothing on the host trusts it.
/// The guest's spawns and deletes go through the host broker
/// (`nested_broker.rs`), which reads every limit, label, and network rule
/// from the host's own registry and settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedContext {
    /// This bot's id.
    pub bot_id: String,
    /// Absent in a pre-broker file: an upgraded guest's stale context
    /// reads back as not brokered.
    #[serde(default)]
    pub brokered: bool,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(NestedContext::read(dir.path()).is_none());
        let path = NestedContext::path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let context = NestedContext {
            bot_id: "bot-a".into(),
            brokered: true,
        };
        std::fs::write(&path, serde_json::to_string(&context).unwrap()).unwrap();
        assert_eq!(NestedContext::read(dir.path()), Some(context));
    }

    #[test]
    fn the_written_context_carries_no_secrets_and_no_rules() {
        let context = NestedContext {
            bot_id: "bot-a".into(),
            brokered: true,
        };
        let text = serde_json::to_string(&context).unwrap();
        assert!(!text.contains("${prime.secrets."), "{text}");
        assert!(!text.contains("networkRules"), "{text}");
        assert!(!text.contains("network_rules"), "{text}");
        assert!(!text.contains("ownerSessionId"), "{text}");
        assert!(!text.contains("maxBots"), "{text}");
        assert!(!text.contains("maxCpu"), "{text}");
        assert!(!text.contains("maxMemoryGb"), "{text}");
    }

    #[test]
    fn an_older_context_file_with_extra_fields_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = NestedContext::path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let older = r#"{
            "botId": "bot-a",
            "ownerSessionId": "owner-1",
            "maxBots": 10,
            "maxCpu": 16,
            "maxMemoryGb": 32,
            "networkRules": {"relay.example.com": {"headers": {"Authorization": "Bearer ${prime.secrets.PRIME_AGENT_BOT_PAUSE_AA}"}}}
        }"#;
        std::fs::write(&path, older).unwrap();
        assert_eq!(
            NestedContext::read(dir.path()),
            Some(NestedContext {
                bot_id: "bot-a".into(),
                brokered: false,
            }),
            "an upgraded guest's stale file reads without its old fields"
        );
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
