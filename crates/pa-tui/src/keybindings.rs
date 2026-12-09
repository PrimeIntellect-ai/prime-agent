use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingDefinition {
    pub default_keys: &'static [&'static str],
    #[allow(dead_code)]
    pub description: &'static str,
    pub default_key_scope: Option<&'static str>,
}

macro_rules! def {
    ($keys:expr, $desc:expr) => {
        KeybindingDefinition {
            default_keys: $keys,
            description: $desc,
            default_key_scope: None,
        }
    };
    ($keys:expr, $desc:expr, scope $scope:expr) => {
        KeybindingDefinition {
            default_keys: $keys,
            description: $desc,
            default_key_scope: Some($scope),
        }
    };
}

mod definitions;

pub use definitions::{APP_KEYBINDINGS, TUI_KEYBINDINGS};

pub type KeybindingsConfig = BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindingConflict {
    pub key: String,
    pub keybindings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedKeyId {
    key: String,
    ctrl: bool,
    shift: bool,
    alt: bool,
    super_key: bool,
}

fn parse_key_id(id: &str) -> Option<ParsedKeyId> {
    let parts: Vec<&str> = id.split('+').collect();
    let raw_key = parts.last()?.trim().to_lowercase();
    if raw_key.is_empty() {
        return None;
    }
    let key = match raw_key.as_str() {
        "esc" => "escape".to_string(),
        other => other.to_string(),
    };
    let mut parsed = ParsedKeyId {
        key,
        ctrl: false,
        shift: false,
        alt: false,
        super_key: false,
    };
    for part in &parts {
        match part.trim().to_lowercase().as_str() {
            "ctrl" => parsed.ctrl = true,
            "shift" => parsed.shift = true,
            "alt" => parsed.alt = true,
            "super" => parsed.super_key = true,
            _ => {}
        }
    }
    Some(parsed)
}

fn normalize_keys(keys: &[String]) -> Vec<String> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for key in keys {
        if seen.insert(key.clone()) {
            out.push(key.clone());
        }
    }
    out
}

pub const KEYBINDING_NAME_MIGRATIONS: &[(&str, &str)] = &[
    ("app.message.dequeue", "app.message.navigateOlder"),
    ("cursorUp", "tui.editor.cursorUp"),
    ("cursorDown", "tui.editor.cursorDown"),
    ("cursorLeft", "tui.editor.cursorLeft"),
    ("cursorRight", "tui.editor.cursorRight"),
    ("cursorWordLeft", "tui.editor.cursorWordLeft"),
    ("cursorWordRight", "tui.editor.cursorWordRight"),
    ("cursorLineStart", "tui.editor.cursorLineStart"),
    ("cursorLineEnd", "tui.editor.cursorLineEnd"),
    ("jumpForward", "tui.editor.jumpForward"),
    ("jumpBackward", "tui.editor.jumpBackward"),
    ("pageUp", "tui.editor.pageUp"),
    ("pageDown", "tui.editor.pageDown"),
    ("deleteCharBackward", "tui.editor.deleteCharBackward"),
    ("deleteCharForward", "tui.editor.deleteCharForward"),
    ("deleteWordBackward", "tui.editor.deleteWordBackward"),
    ("deleteWordForward", "tui.editor.deleteWordForward"),
    ("deleteToLineStart", "tui.editor.deleteToLineStart"),
    ("deleteToLineEnd", "tui.editor.deleteToLineEnd"),
    ("yank", "tui.editor.yank"),
    ("yankPop", "tui.editor.yankPop"),
    ("undo", "tui.editor.undo"),
    ("newLine", "tui.input.newLine"),
    ("submit", "tui.input.submit"),
    ("tab", "tui.input.tab"),
    ("copy", "tui.input.copy"),
    ("selectUp", "tui.select.up"),
    ("selectDown", "tui.select.down"),
    ("selectPageUp", "tui.select.pageUp"),
    ("selectPageDown", "tui.select.pageDown"),
    ("selectConfirm", "tui.select.confirm"),
    ("selectCancel", "tui.select.cancel"),
    ("interrupt", "app.interrupt"),
    ("clear", "app.clear"),
    ("clearInput", "app.input.clear"),
    ("exit", "app.exit"),
    ("suspend", "app.suspend"),
    ("selectModel", "app.model.select"),
    ("expandTools", "app.tools.expand"),
    ("focusSubagents", "app.subagents.focus"),
    ("externalEditor", "app.editor.external"),
    ("followUp", "app.message.followUp"),
    ("dequeue", "app.message.navigateOlder"),
    ("pasteImage", "app.clipboard.pasteImage"),
    ("newSession", "app.session.new"),
    ("tree", "app.session.tree"),
    ("fork", "app.session.fork"),
    ("resume", "app.session.resume"),
    ("agentsBack", "app.agents.back"),
    ("agentsReply", "app.agents.reply"),
    ("agentsNew", "app.agents.new"),
    ("agentsDelete", "app.agents.delete"),
    ("agentsProgram", "app.agents.program"),
    ("agentsFactory", "app.agents.factory"),
    ("agentsRename", "app.agents.rename"),
    ("treeFoldOrUp", "app.tree.foldOrUp"),
    ("treeUnfoldOrDown", "app.tree.unfoldOrDown"),
    ("treeEditLabel", "app.tree.editLabel"),
    ("treeToggleLabelTimestamp", "app.tree.toggleLabelTimestamp"),
];

fn legacy_migration(id: &str) -> Option<&'static str> {
    KEYBINDING_NAME_MIGRATIONS
        .iter()
        .find(|(legacy, _)| *legacy == id)
        .map(|(_, current)| *current)
}

pub type OrderedConfig = Vec<(String, serde_json::Value)>;

#[must_use]
pub fn migrate_keybindings_config(
    raw: &serde_json::Map<String, serde_json::Value>,
) -> (OrderedConfig, bool) {
    let mut migrated = false;
    let mut config: OrderedConfig = Vec::new();
    for (key, value) in raw {
        let Some(next_key) = legacy_migration(key) else {
            config.push((key.clone(), value.clone()));
            continue;
        };
        migrated = true;
        if raw.contains_key(next_key) {
            continue;
        }
        config.push((next_key.to_string(), value.clone()));
    }
    (order_keybindings_config(config), migrated)
}

fn order_keybindings_config(mut config: OrderedConfig) -> OrderedConfig {
    let mut ordered: OrderedConfig = Vec::new();
    for (id, _) in TUI_KEYBINDINGS.iter().chain(APP_KEYBINDINGS.iter()) {
        if let Some(position) = config.iter().position(|(key, _)| key == id) {
            let (_, value) = config.remove(position);
            ordered.push((id.to_string(), value));
        }
    }
    config.sort_by(|a, b| a.0.cmp(&b.0));
    ordered.extend(config);
    ordered
}

fn to_keybindings_config(value: &serde_json::Value) -> Option<Vec<String>> {
    match value {
        serde_json::Value::String(key) => Some(vec![key.clone()]),
        serde_json::Value::Array(entries) => {
            let keys: Option<Vec<String>> = entries
                .iter()
                .map(|entry| entry.as_str().map(str::to_string))
                .collect();
            keys
        }
        _ => None,
    }
}

fn load_raw_config(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let bytes = std::fs::read(path).ok()?;
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    parsed.as_object().cloned()
}

fn load_config(path: &Path) -> KeybindingsConfig {
    let Some(raw) = load_raw_config(path) else {
        return KeybindingsConfig::new();
    };
    let (config, _migrated) = migrate_keybindings_config(&raw);
    let mut bindings = KeybindingsConfig::new();
    for (id, value) in &config {
        if let Some(keys) = to_keybindings_config(value) {
            bindings.insert(id.clone(), keys);
        }
    }
    bindings
}

fn write_json_object(path: &Path, entries: &OrderedConfig) -> Result<()> {
    let mut out = String::from("{\n");
    let count = entries.len();
    for (index, (key, value)) in entries.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&serde_json::to_string(key)?);
        out.push_str(": ");
        out.push_str(&stringify_value(value, 4)?);
        if index + 1 < count {
            out.push(',');
        }
        out.push('\n');
    }
    if count == 0 {
        out = String::from("{}\n");
    } else {
        out.push('}');
        out.push('\n');
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn stringify_value(value: &serde_json::Value, indent: usize) -> Result<String> {
    match value {
        serde_json::Value::Array(entries) => {
            if entries.is_empty() {
                return Ok("[]".to_string());
            }
            let mut out = String::from("[\n");
            for (index, entry) in entries.iter().enumerate() {
                out.push_str(&" ".repeat(indent));
                out.push_str(&stringify_value(entry, indent + 2)?);
                if index + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent.saturating_sub(2)));
            out.push(']');
            Ok(out)
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return Ok("{}".to_string());
            }
            let mut out = String::from("{\n");
            let count = map.len();
            for (index, (key, entry)) in map.iter().enumerate() {
                out.push_str(&" ".repeat(indent));
                out.push_str(&serde_json::to_string(key)?);
                out.push_str(": ");
                out.push_str(&stringify_value(entry, indent + 2)?);
                if index + 1 < count {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent.saturating_sub(2)));
            out.push('}');
            Ok(out)
        }
        scalar => Ok(serde_json::to_string(scalar)?),
    }
}

/// # Errors
///
/// Returns `Err` when serializing or writing the rewritten `keybindings.json` fails.
pub fn migrate_keybindings_file(agent_dir: &Path) -> Result<bool> {
    let config_path = agent_dir.join("keybindings.json");
    let Some(raw) = load_raw_config(&config_path) else {
        return Ok(false);
    };
    let (config, migrated) = migrate_keybindings_config(&raw);
    if !migrated {
        return Ok(false);
    }
    write_json_object(&config_path, &config)?;
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct KeybindingsManager {
    definitions: BTreeMap<&'static str, KeybindingDefinition>,
    resolved: BTreeMap<String, Vec<String>>,
    user_bindings: KeybindingsConfig,
    conflicts: Vec<KeybindingConflict>,
    config_path: Option<PathBuf>,
}

fn all_definitions() -> BTreeMap<&'static str, KeybindingDefinition> {
    let mut map = BTreeMap::new();
    for (id, definition) in TUI_KEYBINDINGS.iter().chain(APP_KEYBINDINGS.iter()) {
        map.insert(*id, definition.clone());
    }
    map
}

impl KeybindingsManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_user_bindings(KeybindingsConfig::new())
    }

    #[must_use]
    pub fn with_user_bindings(user_bindings: KeybindingsConfig) -> Self {
        let definitions = all_definitions();
        let mut manager = Self {
            definitions,
            resolved: BTreeMap::new(),
            user_bindings,
            conflicts: Vec::new(),
            config_path: None,
        };
        manager.rebuild();
        manager
    }

    #[must_use]
    pub fn create(agent_dir: &Path) -> Self {
        let config_path = agent_dir.join("keybindings.json");
        let user_bindings = load_config(&config_path);
        let definitions = all_definitions();
        let mut manager = Self {
            definitions,
            resolved: BTreeMap::new(),
            user_bindings,
            conflicts: Vec::new(),
            config_path: Some(config_path),
        };
        manager.rebuild();
        manager
    }

    pub fn reload(&mut self) {
        let Some(config_path) = &self.config_path else {
            return;
        };
        self.user_bindings = load_config(config_path);
        self.rebuild();
    }

    fn rebuild(&mut self) {
        let mut explicit_claims: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut added_claims: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, keys) in &self.user_bindings {
            let Some(definition) = self.definitions.get(id.as_str()) else {
                continue;
            };
            for key in normalize_keys(keys) {
                let claimants = explicit_claims.entry(key.clone()).or_default();
                if !claimants.contains(id) {
                    claimants.push(id.clone());
                }
                if !definition.default_keys.contains(&key.as_str()) {
                    added_claims.entry(key).or_default().push(id.clone());
                }
            }
        }
        self.conflicts = explicit_claims
            .iter()
            .filter(|(_, claimants)| claimants.len() > 1)
            .map(|(key, claimants)| KeybindingConflict {
                key: key.clone(),
                keybindings: claimants.clone(),
            })
            .collect();
        self.resolved.clear();
        for (id, definition) in &self.definitions {
            let keys = match self.user_bindings.get(*id) {
                Some(user_keys) => normalize_keys(user_keys),
                None => definition
                    .default_keys
                    .iter()
                    .filter(|key| {
                        let Some(scope) = definition.default_key_scope else {
                            return true;
                        };
                        let key: &str = key;
                        !added_claims.get(key).is_some_and(|claimants| {
                            claimants.iter().any(|claimant| {
                                self.definitions
                                    .get(claimant.as_str())
                                    .and_then(|d| d.default_key_scope)
                                    == Some(scope)
                            })
                        })
                    })
                    .map(ToString::to_string)
                    .collect(),
            };
            self.resolved.insert(id.to_string(), keys);
        }
    }

    #[must_use]
    pub fn matches(&self, data: &str, keybinding: &str) -> bool {
        let Some(input) = parse_key_id(data) else {
            return false;
        };
        self.resolved.get(keybinding).is_some_and(|keys| {
            keys.iter()
                .any(|key| parse_key_id(key).is_some_and(|parsed| parsed == input))
        })
    }

    #[must_use]
    pub fn get_keys(&self, keybinding: &str) -> Vec<String> {
        self.resolved.get(keybinding).cloned().unwrap_or_default()
    }

    #[must_use]
    pub fn first_key(&self, keybinding: &str) -> Option<String> {
        self.get_keys(keybinding).into_iter().next()
    }

    #[must_use]
    pub fn key_text(&self, keybinding: &str) -> String {
        format_key_text(&self.get_keys(keybinding).join("/"))
    }

    #[must_use]
    pub fn get_definition(&self, keybinding: &str) -> Option<&KeybindingDefinition> {
        self.definitions.get(keybinding)
    }

    #[must_use]
    pub fn get_user_bindings(&self) -> &KeybindingsConfig {
        &self.user_bindings
    }

    #[must_use]
    pub fn get_conflicts(&self) -> &[KeybindingConflict] {
        &self.conflicts
    }

    #[must_use]
    pub fn get_effective_config(&self) -> BTreeMap<String, Vec<String>> {
        self.resolved.clone()
    }

    pub fn set_user_bindings(&mut self, user_bindings: KeybindingsConfig) {
        self.user_bindings = user_bindings;
        self.rebuild();
    }

    #[must_use]
    pub fn load_from_file(path: &Path) -> Self {
        Self::with_user_bindings(load_config(path))
    }
}

impl Default for KeybindingsManager {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LabelPlatform {
    Macos,
    Other,
}

impl LabelPlatform {
    fn host() -> Self {
        if std::env::consts::OS == "macos" {
            Self::Macos
        } else {
            Self::Other
        }
    }

    fn is_macos(self) -> bool {
        matches!(self, Self::Macos)
    }
}

#[must_use]
pub fn format_key_text(key: &str) -> String {
    format_key_text_on(key, LabelPlatform::host())
}

fn format_key_text_on(key: &str, platform: LabelPlatform) -> String {
    key.split('/')
        .map(|binding| {
            binding
                .split('+')
                .map(|part| match part {
                    "escape" => "Esc".to_string(),
                    "up" => "\u{2191}".to_string(),
                    "down" => "\u{2193}".to_string(),
                    "left" => "\u{2190}".to_string(),
                    "right" => "\u{2192}".to_string(),
                    "pageUp" => "PageUp".to_string(),
                    "pageDown" => "PageDown".to_string(),
                    // macOS labels the modifier after the keyboard row
                    // (Option), like TS formatKeyPart's darwin branch.
                    "alt" if platform.is_macos() => "Option".to_string(),
                    // The macOS Cmd key — a prompt-editor-keybinds label
                    // addition (TS never renders a super binding).
                    "super" if platform.is_macos() => "Cmd".to_string(),
                    other => {
                        let mut c = other.chars();
                        match c.next() {
                            Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                            None => String::new(),
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
#[must_use]
pub(crate) fn host_alt_label() -> &'static str {
    if std::env::consts::OS == "macos" {
        "Option"
    } else {
        "Alt"
    }
}

#[cfg(test)]
mod tests;
