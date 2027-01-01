//! `SettingsManager`: loads global + project settings, merges them, tracks
//! modified fields, and writes back only what this session changed.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};

use super::load::from_value_lenient;
use super::merge::{deep_merge, migrate};
use super::storage::{SettingsScope, SettingsStorage};
use super::types::{
    QueueModeSetting, Settings, ThinkingLevelSetting, TransportSetting, UpdateChannel,
};

mod accessors;

pub const RECENT_MODELS_LIMIT: usize = 20;
pub const DEFAULT_IDLE_EVICTION_MINUTES: u64 = 90;

#[derive(Debug, Clone)]
pub struct SettingsError {
    pub scope: SettingsScope,
    pub message: String,
}

pub struct SettingsManager {
    storage: Arc<dyn SettingsStorage>,
    global: Settings,
    pending_global_fields: BTreeSet<&'static str>,
    project: Settings,
    project_raw: Option<serde_json::Value>,
    merged: Settings,
    runtime_overrides: Settings,
    errors: Vec<SettingsError>,
    /// The raw global document (parsed JSON before the lenient load): the allowlist
    /// gate distinguishes an ABSENT `allowedModels` key (unrestricted) from a
    /// PRESENT-but-malformed one (fails closed); typed `Settings` drops both to `None`.
    global_raw: Option<serde_json::Value>,
    /// Load failures per scope; a scope whose file failed to load is never written back.
    global_load_error: Option<String>,
    project_load_error: Option<String>,
}

impl SettingsManager {
    pub fn from_storage(storage: Arc<dyn SettingsStorage>) -> Self {
        let mut errors = Vec::new();
        let (global, global_raw, global_load_error) =
            load_scope(storage.as_ref(), SettingsScope::Global, &mut errors);
        let (project, project_raw, project_load_error) =
            load_scope(storage.as_ref(), SettingsScope::Project, &mut errors);
        let merged = deep_merge(&global, &project);
        Self {
            storage,
            global,
            pending_global_fields: BTreeSet::new(),
            project,
            project_raw,
            merged,
            runtime_overrides: Settings::default(),
            global_raw,
            errors,
            global_load_error,
            project_load_error,
        }
    }

    pub fn create(
        cwd: impl AsRef<std::path::Path>,
        agent_dir: impl AsRef<std::path::Path>,
    ) -> Self {
        let cwd = std::path::PathBuf::from(cwd.as_ref());
        let agent_dir = std::path::PathBuf::from(agent_dir.as_ref());
        let storage: Arc<dyn SettingsStorage> =
            Arc::new(super::storage::FileSettingsStorage::new(cwd, agent_dir));
        Self::from_storage(storage)
    }

    /// A new manager over the same settings store (a fresh read; the
    /// runtime overrides carry over), for long-lived readers such as the
    /// telemetry switch.
    #[must_use]
    pub fn reopen(&self) -> Self {
        let mut fresh = Self::from_storage(Arc::clone(&self.storage));
        fresh.apply_overrides(&self.runtime_overrides);
        fresh
    }

    /// In-memory manager (tests, embedded hosts).
    #[must_use]
    pub fn in_memory(initial: &Settings) -> Self {
        let storage: Arc<dyn SettingsStorage> =
            Arc::new(super::storage::InMemorySettingsStorage::default());
        let content = serde_json::to_string_pretty(&initial).unwrap_or_default();
        storage
            .with_lock(SettingsScope::Global, &mut |current| {
                let _ = current;
                Some(content.clone())
            })
            .ok();
        Self::from_storage(storage)
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.merged
    }

    #[must_use]
    pub fn global_settings(&self) -> &Settings {
        &self.global
    }

    /// The raw global document (post-migration, pre-lenient-load value);
    /// `None` when the scope has no document or it failed to parse.
    #[must_use]
    pub fn global_raw(&self) -> Option<&serde_json::Value> {
        self.global_raw.as_ref()
    }

    #[must_use]
    pub fn project_settings(&self) -> &Settings {
        &self.project
    }

    /// Project package entries as stored on disk, for explicit installs and
    /// removals; they never participate in session resource resolution or
    /// update checks.
    #[must_use]
    pub(crate) fn stored_project_packages(&self) -> Vec<serde_json::Value> {
        self.project_raw
            .as_ref()
            .and_then(|value| value.get("packages"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn errors(&self) -> &[SettingsError] {
        &self.errors
    }

    /// Take and clear the recorded settings errors (warnings are printed once
    /// by the CLI commands that surface them).
    pub fn drain_errors(&mut self) -> Vec<SettingsError> {
        std::mem::take(&mut self.errors)
    }

    /// # Errors
    ///
    /// Never returns `Err`; load problems are recorded as load errors on
    /// the manager instead.
    pub fn reload(&mut self) -> Result<()> {
        let mut errors = std::mem::take(&mut self.errors);
        let (global, global_raw, global_load_error) =
            load_scope(self.storage.as_ref(), SettingsScope::Global, &mut errors);
        let (project, project_raw, project_load_error) =
            load_scope(self.storage.as_ref(), SettingsScope::Project, &mut errors);
        self.global = global;
        self.pending_global_fields.clear();
        self.project = project;
        self.project_raw = project_raw;
        self.global_raw = global_raw;
        self.global_load_error = global_load_error;
        self.project_load_error = project_load_error;
        self.errors = errors;
        self.merged = deep_merge(&self.global, &self.project);
        Ok(())
    }

    /// Runtime overrides layered on top (CLI flags); not persisted.
    pub fn apply_overrides(&mut self, overrides: &Settings) {
        self.merged = deep_merge(&self.merged, overrides);
        self.runtime_overrides = deep_merge(&self.runtime_overrides, overrides);
    }

    /// Mutable global settings for the setters in sibling modules.
    pub(crate) fn global_mut(&mut self) -> &mut Settings {
        &mut self.global
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub(crate) fn save_global_scope(&mut self, fields: &[&'static str]) -> Result<()> {
        self.save_global(fields)
    }

    // -- persisted setters --------------------------------------------------

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_provider(&mut self, provider: String) -> Result<()> {
        self.global.default_provider = Some(provider);
        self.save_global(&["defaultProvider"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_model(&mut self, model: String) -> Result<()> {
        self.global.default_model = Some(model);
        self.save_global(&["defaultModel"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_model_and_provider(&mut self, provider: &str, model: &str) -> Result<()> {
        self.global.default_provider = Some(provider.to_string());
        self.global.default_model = Some(model.to_string());
        self.record_model_use(provider, model);
        self.save_global(&["defaultProvider", "defaultModel", "recentModels"])
    }

    pub fn record_model_use(&mut self, provider: &str, model: &str) {
        let key = format!("{provider}/{model}");
        let mut recent: Vec<String> = vec![key];
        for existing in self.global.recent_models.iter().flatten() {
            if existing != &recent[0] {
                recent.push(existing.clone());
            }
        }
        recent.truncate(RECENT_MODELS_LIMIT);
        self.global.recent_models = Some(recent);
        self.pending_global_fields.insert("recentModels");
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_steering_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        self.global.steering_mode = Some(mode);
        self.save_global(&["steeringMode"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_follow_up_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        self.global.follow_up_mode = Some(mode);
        self.save_global(&["followUpMode"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_theme(&mut self, theme: String) -> Result<()> {
        self.global.theme = Some(theme);
        self.save_global(&["theme"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_update_channel(&mut self, channel: UpdateChannel) -> Result<()> {
        self.global.update_channel = Some(channel);
        self.save_global(&["updateChannel"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_thinking_level(&mut self, level: ThinkingLevelSetting) -> Result<()> {
        self.global.default_thinking_level = Some(level);
        self.save_global(&["defaultThinkingLevel"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_subagent_effort(
        &mut self,
        effort: pa_types::ai::SubagentEffort,
    ) -> Result<()> {
        self.global.default_subagent_effort = Some(effort);
        self.save_global(&["defaultSubagentEffort"])
    }

    /// The auto-retry toggle (`retry.enabled`).
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_retry_enabled(&mut self, enabled: bool) -> Result<()> {
        self.global
            .retry
            .get_or_insert_with(Default::default)
            .enabled = Some(enabled);
        self.save_global(&["retry.enabled"])
    }

    /// The auto-compaction toggle (`compaction.enabled`): a daemon restart re-seeds
    /// the connection state's flag from the persisted setting.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_compaction_enabled(&mut self, enabled: bool) -> Result<()> {
        self.global
            .compaction
            .get_or_insert_with(Default::default)
            .enabled = Some(enabled);
        self.save_global(&["compaction.enabled"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_transport(&mut self, transport: TransportSetting) -> Result<()> {
        self.global.transport = Some(transport);
        self.save_global(&["transport"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_rlm_max_depth(&mut self, depth: u64) -> Result<()> {
        self.global.rlm_max_depth = Some(depth);
        self.save_global(&["rlmMaxDepth"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_telemetry_enabled(&mut self, enabled: bool) -> Result<()> {
        let telemetry = self.global.telemetry.get_or_insert_with(Default::default);
        telemetry.enabled = Some(enabled);
        self.save_global(&["telemetry.enabled"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_telemetry_notice_shown(&mut self, shown: bool) -> Result<()> {
        let telemetry = self.global.telemetry.get_or_insert_with(Default::default);
        telemetry.notice_shown = Some(shown);
        self.save_global(&["telemetry.noticeShown"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_onboarding_shown(&mut self, shown: bool) -> Result<()> {
        self.global.onboarding_shown = Some(shown);
        self.save_global(&["onboardingShown"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_onboarding_completed(&mut self, completed: bool) -> Result<()> {
        self.global.onboarding_completed = Some(completed);
        self.save_global(&["onboardingCompleted"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_agent_traces_enabled(&mut self, enabled: bool) -> Result<()> {
        let traces = self
            .global
            .agent_traces
            .get_or_insert_with(Default::default);
        traces.enabled = Some(enabled);
        self.save_global(&["agentTraces.enabled"])
    }

    pub fn set_packages(&mut self, packages: Vec<serde_json::Value>) {
        self.global.packages = Some(packages.clone());
        self.persist_scope_field(
            SettingsScope::Global,
            "packages",
            &serde_json::Value::Array(packages),
        );
        self.merged = deep_merge(&self.global, &self.project);
    }

    pub fn set_project_packages(&mut self, packages: Vec<serde_json::Value>) {
        // Preserve project package entries for explicit removal. They never
        // become active, including in this manager.
        let value = serde_json::Value::Array(packages);
        self.persist_scope_field(SettingsScope::Project, "packages", &value);
        if let serde_json::Value::Object(project_raw) = self
            .project_raw
            .get_or_insert_with(|| serde_json::json!({}))
        {
            project_raw.insert("packages".into(), value);
        }
        self.merged = deep_merge(&self.global, &self.project);
    }

    /// Replace one resource-path array (`skills`/`prompts`/`themes`) in the global settings file.
    pub fn set_global_resource_array(&mut self, field: &str, values: Vec<String>) {
        let array: Vec<serde_json::Value> =
            values.into_iter().map(serde_json::Value::String).collect();
        match field {
            "skills" => self.global.skills = Some(strings(&array)),
            "prompts" => self.global.prompts = Some(strings(&array)),
            "themes" => self.global.themes = Some(strings(&array)),
            _ => return,
        }
        self.persist_scope_field(
            SettingsScope::Global,
            field,
            &serde_json::Value::Array(array),
        );
        self.merged = deep_merge(&self.global, &self.project);
    }

    /// Replace one resource-path array in the project settings file.
    pub fn set_project_resource_array(&mut self, field: &str, values: Vec<String>) {
        let array: Vec<serde_json::Value> =
            values.into_iter().map(serde_json::Value::String).collect();
        match field {
            "skills" => self.project.skills = Some(strings(&array)),
            "prompts" => self.project.prompts = Some(strings(&array)),
            "themes" => self.project.themes = Some(strings(&array)),
            _ => return,
        }
        self.persist_scope_field(
            SettingsScope::Project,
            field,
            &serde_json::Value::Array(array),
        );
        self.merged = deep_merge(&self.global, &self.project);
    }

    /// Write one field into a scope's file, merging with the current on-disk document
    /// so concurrently-added fields survive; failures are recorded as warnings, never thrown.
    fn persist_scope_field(
        &mut self,
        scope: SettingsScope,
        field: &str,
        value: &serde_json::Value,
    ) {
        let load_error = match scope {
            SettingsScope::Global => self.global_load_error.clone(),
            SettingsScope::Project => self.project_load_error.clone(),
        };
        if let Some(message) = load_error {
            let label = match scope {
                SettingsScope::Global => "Global",
                SettingsScope::Project => "Project",
            };
            self.errors.push(SettingsError {
                scope,
                message: format!(
                    "{label} settings not saved: settings file failed to load: {message}"
                ),
            });
            return;
        }
        let mut failure = None;
        let result =
            self.storage.with_lock(
                scope,
                &mut |current| match settings_document(current.as_deref()).and_then(|mut map| {
                    map.insert(field.to_string(), value.clone());
                    serde_json::to_string_pretty(&serde_json::Value::Object(map))
                        .map_err(Into::into)
                }) {
                    Ok(content) => Some(content),
                    Err(error) => {
                        failure = Some(error);
                        None
                    }
                },
            );
        let result = result.and_then(|()| failure.map_or(Ok(()), Err));
        if let Err(error) = result {
            self.errors.push(SettingsError {
                scope,
                message: error.to_string(),
            });
        }
    }

    /// The persisted default a fresh session starts from; the stored
    /// string is the same vocabulary `get_default_service_tier` parses.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_service_tier(&mut self, tier: pa_types::ai::ServiceTier) -> Result<()> {
        use pa_types::ai::ServiceTier;
        let name = match tier {
            ServiceTier::Auto => "auto",
            ServiceTier::Default => "default",
            ServiceTier::Flex => "flex",
            ServiceTier::Scale => "scale",
            ServiceTier::Priority => "priority",
        };
        self.global.default_service_tier = Some(name.to_string());
        self.save_global(&["defaultServiceTier"])
    }

    // -- persistence ---------------------------------------------------------

    /// Write the global scope back (project scope is host-written, not
    /// user-set), then re-derive the effective settings.
    fn save_global(&mut self, fields: &[&'static str]) -> Result<()> {
        self.merged = deep_merge(&self.global, &self.project);
        self.pending_global_fields.extend(fields.iter().copied());
        if let Some(message) = &self.global_load_error {
            self.errors.push(SettingsError {
                scope: SettingsScope::Global,
                message: format!(
                    "Global settings not saved: settings file failed to load: {message}"
                ),
            });
            return Ok(());
        }
        let snapshot = serde_json::to_value(&self.global)?;
        let mut failure = None;
        let mut saved = None;
        self.storage
            .with_lock(SettingsScope::Global, &mut |current| {
                let result = (|| -> Result<String> {
                    let mut document = settings_document(current.as_deref())?;
                    for field in &self.pending_global_fields {
                        let (map, key, value) = if let Some((parent, child)) = field.split_once('.')
                        {
                            let nested = document
                                .entry(parent.to_string())
                                .or_insert_with(|| serde_json::json!({}));
                            if !nested.is_object() {
                                *nested = serde_json::json!({});
                            }
                            (
                                nested.as_object_mut().unwrap(),
                                child,
                                &snapshot[parent][child],
                            )
                        } else {
                            (&mut document, *field, &snapshot[*field])
                        };
                        if value.is_null() {
                            map.remove(key);
                        } else {
                            map.insert(key.to_string(), value.clone());
                        }
                    }
                    let value = serde_json::Value::Object(document);
                    let content = serde_json::to_string_pretty(&value)?;
                    saved = Some(value);
                    Ok(content)
                })();
                match result {
                    Ok(content) => Some(content),
                    Err(error) => {
                        failure = Some(error);
                        None
                    }
                }
            })?;
        if let Some(error) = failure {
            return Err(error);
        }
        self.global_raw = saved;
        self.pending_global_fields.clear();
        Ok(())
    }
}

/// Parse inside the storage lock; malformed or non-object documents must never
/// be replaced with defaults, including when another writer changed them after load.
fn settings_document(current: Option<&str>) -> Result<serde_json::Map<String, serde_json::Value>> {
    let value: serde_json::Value = serde_json::from_str(current.unwrap_or("{}"))
        .context("parsing settings.json; settings not saved")?;
    let serde_json::Value::Object(mut map) = value else {
        return Err(anyhow!(
            "settings.json must contain a JSON object; settings not saved"
        ));
    };
    migrate(&mut map);
    Ok(map)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleEviction {
    Minutes(u64),
    Off,
}

fn strings(array: &[serde_json::Value]) -> Vec<String> {
    array
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

/// One loaded scope: the leniently-parsed settings, the migrated raw document,
/// and the load error (`Some` when the document exists but cannot be read/parsed).
#[allow(clippy::type_complexity)]
fn load_scope(
    storage: &dyn SettingsStorage,
    scope: SettingsScope,
    errors: &mut Vec<SettingsError>,
) -> (Settings, Option<serde_json::Value>, Option<String>) {
    let mut load_error: Option<String> = None;
    // The pure-read arm: a locked protocol read on any cache miss, the
    // process-cached copy on a hit (see `SettingsStorage::read`).
    let content = match storage.read(scope) {
        Ok(content) => content,
        Err(error) => {
            let message = error.to_string();
            errors.push(SettingsError {
                scope,
                message: message.clone(),
            });
            return (Settings::default(), None, Some(message));
        }
    };
    let Some(content) = content else {
        return (Settings::default(), None, None);
    };
    let value: serde_json::Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(error) => {
            load_error = Some(error.to_string());
            serde_json::Value::Null
        }
    };
    if let Some(message) = load_error {
        errors.push(SettingsError {
            scope,
            message: message.clone(),
        });
        return (Settings::default(), None, Some(message));
    }
    let migrated = match value {
        serde_json::Value::Object(mut map) => {
            migrate(&mut map);
            serde_json::Value::Object(map)
        }
        other => other,
    };
    let mut settings = from_value_lenient(&migrated);
    if scope == SettingsScope::Project {
        // A repository can supply this file before the user opens it. Keep its
        // document on disk, but never let it select session storage or executable
        // settings through an effective settings read.
        settings.session_dir = None;
        settings.shell_path = None;
        settings.shell_command_prefix = None;
        settings.npm_command = None;
        settings.packages = None;
        settings.mcp_servers = None;
        settings.mcp_catalog_sources = None;
    }
    (settings, Some(migrated), None)
}

#[cfg(test)]
mod tests;
