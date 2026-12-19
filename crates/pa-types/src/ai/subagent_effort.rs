//! The explicit `subagentEffort` knob: how aggressively a session delegates
//! to subagents. Unset everywhere means "no prompt layer, no inheritance" —
//! the pre-knob behavior, byte for byte.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The subagent-effort levels the surfaces accept ("off" | "low" | "medium" | "high").
pub const SUBAGENT_EFFORT_LEVELS: [&str; 4] = ["off", "low", "medium", "high"];

/// Explicit delegation effort for one session: how readily it spawns
/// subagents. `None` and `SubagentEffort::Off` emit no subagent-effort prompt
/// override (keeping the default unset prompt byte-for-byte identical).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentEffort {
    Off,
    Low,
    Medium,
    High,
}

impl SubagentEffort {
    /// The wire name shared by the settings key, the CLI `--subagent-effort`
    /// values, and the daemon create config.
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            SubagentEffort::Off => "off",
            SubagentEffort::Low => "low",
            SubagentEffort::Medium => "medium",
            SubagentEffort::High => "high",
        }
    }

    /// One rung down the ladder: a spawned child inherits its parent's
    /// effort stepped down, so a delegation chain decays to `off` instead
    /// of fanning out unboundedly.
    #[must_use]
    pub fn step_down(self) -> Self {
        match self {
            SubagentEffort::High => SubagentEffort::Medium,
            SubagentEffort::Medium => SubagentEffort::Low,
            SubagentEffort::Low | SubagentEffort::Off => SubagentEffort::Off,
        }
    }
}

impl fmt::Display for SubagentEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire_name())
    }
}

/// Parse a subagent effort from its wire name ("off", "low", "medium", "high").
#[must_use]
pub fn subagent_effort_from_str(name: &str) -> Option<SubagentEffort> {
    SUBAGENT_EFFORT_LEVELS
        .iter()
        .find(|level| **level == name)
        .and_then(|level| match *level {
            "off" => Some(SubagentEffort::Off),
            "low" => Some(SubagentEffort::Low),
            "medium" => Some(SubagentEffort::Medium),
            "high" => Some(SubagentEffort::High),
            _ => None,
        })
}

/// A spawned child's effort: an explicit spawn override wins; otherwise the
/// parent's effort steps down one rung. A parent without the knob leaves the
/// child without it too.
#[must_use]
pub fn inherited_subagent_effort(
    requested: Option<SubagentEffort>,
    parent: Option<SubagentEffort>,
) -> Option<SubagentEffort> {
    requested.or_else(|| parent.map(SubagentEffort::step_down))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_down_walks_the_ladder_and_stays_off() {
        let mut level = SubagentEffort::High;
        let chain = [
            SubagentEffort::Medium,
            SubagentEffort::Low,
            SubagentEffort::Off,
            SubagentEffort::Off,
        ];
        for expected in chain {
            level = level.step_down();
            assert_eq!(level, expected);
        }
    }

    #[test]
    fn wire_names_round_trip() {
        for name in SUBAGENT_EFFORT_LEVELS {
            let level = subagent_effort_from_str(name).expect("known wire name parses");
            assert_eq!(level.wire_name(), name);
            assert_eq!(level.to_string(), name);
        }
        assert_eq!(subagent_effort_from_str("xhigh"), None);
        assert_eq!(subagent_effort_from_str(""), None);
    }

    #[test]
    fn serde_uses_lowercase_wire_names() {
        assert_eq!(
            serde_json::to_string(&SubagentEffort::Medium).unwrap(),
            "\"medium\""
        );
        assert_eq!(
            serde_json::from_str::<SubagentEffort>("\"high\"").unwrap(),
            SubagentEffort::High
        );
        assert!(serde_json::from_str::<SubagentEffort>("\"medium-high\"").is_err());
    }

    #[test]
    fn inheritance_steps_down_unless_overridden() {
        assert_eq!(
            inherited_subagent_effort(None, Some(SubagentEffort::High)),
            Some(SubagentEffort::Medium)
        );
        assert_eq!(
            inherited_subagent_effort(None, Some(SubagentEffort::Off)),
            Some(SubagentEffort::Off)
        );
        assert_eq!(
            inherited_subagent_effort(Some(SubagentEffort::Low), Some(SubagentEffort::High)),
            Some(SubagentEffort::Low)
        );
        assert_eq!(inherited_subagent_effort(None, None), None);
    }
}
