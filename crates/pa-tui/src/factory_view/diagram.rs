use serde_json::Value;

use super::get_either;
use crate::theme::ThemeColor;

fn scrubbed(text: &str) -> String {
    crate::menu_panel::scrub_controls(text)
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryState {
    pub id: String,
    pub entry: bool,
    pub lifecycle: String,
    pub max_entries: u64,
    pub subagent: Option<String>,
    pub python: Option<String>,
    pub model: Option<String>,
    pub label: Option<String>,
}

impl FactoryState {
    pub fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            id: scrubbed(value.get("id")?.as_str()?),
            entry: value.get("entry").and_then(Value::as_bool).unwrap_or(false),
            lifecycle: value
                .get("lifecycle")
                .and_then(Value::as_str)
                .map_or_else(|| "task".to_string(), scrubbed),
            max_entries: get_either(value, "max_entries", "maxEntries")
                .and_then(Value::as_u64)
                .unwrap_or(1),
            subagent: value
                .get("subagent")
                .and_then(Value::as_str)
                .map(scrubbed)
                .filter(|text| !text.is_empty()),
            python: value
                .get("python")
                .and_then(Value::as_str)
                .map(scrubbed)
                .filter(|text| !text.is_empty()),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .map(scrubbed)
                .filter(|text| !text.is_empty()),
            label: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryTransition {
    pub from: Vec<String>,
    pub to: String,
    pub when: Option<String>,
}

impl FactoryTransition {
    pub fn parse(value: &Value) -> Option<Self> {
        let from = match value.get("from") {
            Some(Value::Array(sources)) => sources
                .iter()
                .filter_map(|source| source.as_str())
                .map(scrubbed)
                .collect::<Vec<_>>(),
            Some(Value::String(source)) => vec![scrubbed(source)],
            _ => return None,
        };
        if from.is_empty() {
            return None;
        }
        Some(Self {
            from,
            to: scrubbed(value.get("to")?.as_str()?),
            when: value
                .get("when")
                .and_then(format_guard)
                .map(|guard| scrubbed(&guard))
                .filter(|guard| !guard.is_empty()),
        })
    }

    pub fn edge_label(&self) -> String {
        self.from.join(" + ")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryEdge {
    pub from: Vec<String>,
    pub to: String,
    pub when: Option<String>,
}

impl FactoryEdge {
    pub fn parse(value: &Value) -> Option<Self> {
        let from = match value.get("from") {
            Some(Value::Array(sources)) => sources
                .iter()
                .filter_map(|source| source.as_str())
                .map(scrubbed)
                .collect::<Vec<_>>(),
            Some(Value::String(source)) => vec![scrubbed(source)],
            _ => return None,
        };
        if from.is_empty() {
            return None;
        }
        Some(Self {
            from,
            to: scrubbed(value.get("to")?.as_str()?),
            when: value
                .get("when")
                .and_then(format_guard)
                .map(|guard| scrubbed(&guard))
                .filter(|guard| !guard.is_empty()),
        })
    }

    pub fn edge_label(&self) -> String {
        self.from.join(" + ")
    }

    pub fn matches(&self, transition: &FactoryTransition) -> bool {
        self.to == transition.to
            && self.from.len() == transition.from.len()
            && self
                .from
                .iter()
                .all(|source| transition.from.contains(source))
            && self.when == transition.when
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryInstance {
    pub status: String,
    pub child: Option<String>,
    /// The entry the instance belongs to and its index in it (a foreach
    /// fans one entry out to many instances).
    pub entry: u64,
    pub index: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryNodeState {
    pub status: String,
    pub entries_used: u64,
    pub max_entries: u64,
    pub entries: Vec<String>,
    pub instances: Vec<FactoryInstance>,
    pub error: Option<String>,
    pub running: Option<u64>,
    pub queued: Option<u64>,
}

impl FactoryNodeState {
    pub fn parse(value: &Value) -> Option<Self> {
        let entries = value
            .get("entries")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|entry| entry.get("status").and_then(Value::as_str))
                    .map(scrubbed)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            status: scrubbed(value.get("status")?.as_str()?),
            entries,
            entries_used: get_either(value, "entries_used", "entriesUsed")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            max_entries: get_either(value, "max_entries", "maxEntries")
                .and_then(Value::as_u64)
                .unwrap_or(1),
            instances: value
                .get("instances")
                .and_then(Value::as_array)
                .map(|instances| {
                    instances
                        .iter()
                        .filter_map(|instance| {
                            Some(FactoryInstance {
                                status: scrubbed(instance.get("status")?.as_str()?),
                                child: instance
                                    .get("child")
                                    .and_then(Value::as_str)
                                    .filter(|child| !child.is_empty())
                                    .map(str::to_string),
                                entry: instance
                                    .get("entry")
                                    .and_then(Value::as_u64)
                                    .unwrap_or_default(),
                                index: instance
                                    .get("index")
                                    .and_then(Value::as_u64)
                                    .unwrap_or_default(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            error: value.get("error").and_then(Value::as_str).map(scrubbed),
            running: value.get("running").and_then(Value::as_u64),
            queued: value.get("queued").and_then(Value::as_u64),
        })
    }

    pub fn signature(&self) -> String {
        format!(
            "{}/{}:{}[{}]",
            self.status,
            self.entries_used,
            self.max_entries,
            self.instances
                .iter()
                .map(|instance| instance.status.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    #[must_use]
    pub fn latest_child(&self) -> Option<(&str, &FactoryInstance)> {
        self.instances
            .iter()
            .rev()
            .find_map(|instance| Some((instance.child.as_deref()?, instance)))
    }

    pub fn is_active(&self) -> bool {
        if self.entries.is_empty() {
            return self.status == "running";
        }
        self.entries
            .iter()
            .any(|status| status == "pending" || status == "running")
            || self.status == "running"
            || self.running_agents() > 0
            || self.queued_agents() > 0
    }

    #[must_use]
    pub fn running_agents(&self) -> u64 {
        self.running
            .unwrap_or_else(|| self.instance_count("running"))
    }

    #[must_use]
    pub fn queued_agents(&self) -> u64 {
        self.queued
            .unwrap_or_else(|| self.instance_count("pending"))
    }

    fn instance_count(&self, status: &str) -> u64 {
        self.instances
            .iter()
            .filter(|row| row.status == status)
            .count() as u64
    }

    #[must_use]
    pub fn occupancy_label(&self) -> String {
        let running = self.running_agents();
        let queued = self.queued_agents();
        if running == 0 && queued == 0 {
            String::new()
        } else {
            format!("{running} run · {queued} queued")
        }
    }

    #[must_use]
    pub fn status_line(&self, state: &FactoryState) -> String {
        let mut text = self.status.clone();
        if state.max_entries > 1 {
            text.push(' ');
            text.push_str(&self.entries_used.min(state.max_entries).to_string());
            text.push('/');
            text.push_str(&state.max_entries.to_string());
        }
        if let Some(error) = &self.error {
            text.push_str(" (");
            text.push_str(error);
            text.push(')');
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FactoryUsage {
    pub running: u64,
    pub settled: u64,
    pub spawns: u64,
    pub tool_uses: u64,
    pub max_parallel: u64,
    pub transitions_fired: u64,
}

impl FactoryUsage {
    pub fn parse(value: Option<&Value>) -> Option<Self> {
        let value = value?;
        Some(Self {
            running: value
                .get("running")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            settled: value
                .get("settled")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            spawns: value
                .get("spawns")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            tool_uses: get_either(value, "tool_uses", "toolUses")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            max_parallel: get_either(value, "max_parallel", "maxParallel")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            transitions_fired: get_either(value, "transitions_fired", "transitionsFired")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        })
    }
}

#[must_use]
pub fn node_glyph(status: &str) -> (&'static str, ThemeColor) {
    match status {
        "running" => ("●", ThemeColor::Accent),
        "pending" => ("◐", ThemeColor::Dim),
        "done" => ("✓", ThemeColor::Muted),
        "error" => ("✗", ThemeColor::Error),
        "cancelled" => ("⊘", ThemeColor::Muted),
        _ => ("○", ThemeColor::Dim),
    }
}

#[must_use]
pub fn run_state_color(state: Option<&str>) -> ThemeColor {
    match state {
        Some("running" | "stopping") => ThemeColor::Accent,
        Some("paused") => ThemeColor::Warning,
        Some("done") => ThemeColor::Success,
        Some("failed" | "stopped") => ThemeColor::Error,
        _ => ThemeColor::Muted,
    }
}
#[must_use]
pub fn format_guard(when: &Value) -> Option<String> {
    let object = when.as_object()?;
    let output = object.get("output").and_then(Value::as_str)?;
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .map(|path| format!(".{path}"))
        .unwrap_or_default();
    let op = object.get("op").and_then(Value::as_str).unwrap_or("eq");
    match object.get("value") {
        Some(value) => Some(format!(
            "{output}{path} {op} {}",
            serde_json::to_string(value).ok()?
        )),
        None => Some(format!("{output}{path} {op}")),
    }
}
