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

    /// The recorded global-scope load failure (`Some` when the file
    /// exists but cannot be read or parsed; saves for that scope are
    /// then skipped rather than rewriting a document it could not
    /// load).
    pub(crate) fn global_load_error(&self) -> Option<&str> {
        self.global_load_error.as_deref()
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

    /// `markdown.codeBlockIndent`: the string the chat markdown renderer
    /// indents fenced code blocks by (TS default: two spaces).
    #[must_use]
    pub fn get_code_block_indent(&self) -> String {
        self.settings()
            .markdown
            .as_ref()
            .and_then(|markdown| markdown.code_block_indent.clone())
            .unwrap_or_else(|| "  ".to_string())
    }

    /// `terminal.fullscreenMouse`: whether the fullscreen transcript
    /// surface enables mouse tracking and wheel scrolling.
    #[must_use]
    pub fn get_fullscreen_mouse(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.fullscreen_mouse)
            .unwrap_or(true)
    }

    /// `terminal.showImages`: whether image blocks in tool results render
    /// their type/dimension metadata rows (TS default: true).
    #[must_use]
    pub fn get_show_images(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.show_images)
            .unwrap_or(true)
    }

    /// `treeFilterMode`: the `/tree` selector's initial filter; an unset
    /// or invalid value falls back to `user-only` (the TS default).
    #[must_use]
    pub fn get_tree_filter_mode(&self) -> String {
        let mode = self.settings().tree_filter_mode.clone().unwrap_or_default();
        let valid = ["default", "no-tools", "user-only", "labeled-only", "all"];
        if valid.contains(&mode.as_str()) && !mode.is_empty() {
            mode
        } else {
            "user-only".to_string()
        }
    }

    /// `chatDetail`: the conversation-detail level the chat starts at; an unset or
    /// invalid value falls back to `overview` (operator directive 2026-09-28).
    #[must_use]
    pub fn get_chat_detail(&self) -> String {
        match self.settings().chat_detail.as_deref() {
            Some("details") => "details",
            Some("all") => "all",
            _ => "overview",
        }
        .to_string()
    }

    /// `agentsViewDetail`: the agents-view row mode; an unset or invalid
    /// value falls back to `concise`.
    #[must_use]
    pub fn get_agents_view_detail(&self) -> String {
        match self.settings().agents_view_detail.as_deref() {
            Some("details") => "details",
            Some("all") => "all",
            _ => "concise",
        }
        .to_string()
    }

    #[must_use]
    pub fn get_branch_summary_skip_prompt(&self) -> bool {
        self.settings()
            .branch_summary
            .as_ref()
            .and_then(|branch_summary| branch_summary.skip_prompt)
            .unwrap_or(false)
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

    /// The global shown flag with the legacy global completed flag as fallback.
    #[must_use]
    pub fn get_onboarding_shown(&self) -> bool {
        self.global
            .onboarding_shown
            .or(self.global.onboarding_completed)
            .unwrap_or(false)
    }

    /// The auto-compaction toggle, on until the user opts out.
    #[must_use]
    pub fn get_compaction_enabled(&self) -> bool {
        self.merged
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.enabled)
            .unwrap_or(true)
    }

    /// Trace uploads require global opt-in. Project and runtime settings can only disable them.
    #[must_use]
    pub fn get_agent_traces_enabled(&self) -> bool {
        self.global
            .agent_traces
            .as_ref()
            .is_some_and(|traces| traces.enabled == Some(true))
            && [
                self.project.agent_traces.as_ref(),
                self.runtime_overrides.agent_traces.as_ref(),
            ]
            .iter()
            .all(|scope| scope.and_then(|traces| traces.enabled).unwrap_or(true))
    }

    /// Whether the user has made a global trace-sharing choice.
    #[must_use]
    pub fn agent_traces_choice_written(&self) -> bool {
        self.global
            .agent_traces
            .as_ref()
            .and_then(|traces| traces.enabled)
            .is_some()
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

    // -- getters with TS semantics ------------------------------------------

    #[must_use]
    pub fn get_default_provider(&self) -> Option<&str> {
        self.merged.default_provider.as_deref()
    }

    #[must_use]
    pub fn get_default_model(&self) -> Option<&str> {
        self.merged.default_model.as_deref()
    }

    /// Model for `rlm.spawn` without a pinned model; unset inherits parent.
    #[must_use]
    pub fn get_subagent_default_model(&self) -> Option<String> {
        self.merged
            .subagent_default_model
            .as_ref()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }

    #[must_use]
    pub fn get_auxiliary_model(&self) -> Option<&str> {
        self.merged.auxiliary_model.as_deref()
    }

    /// The "provider/model-id" (or bare id) reference serving image turns on models
    /// without image input; malformed values behave as unset and the refusal names the setting.
    #[must_use]
    pub fn get_image_model(&self) -> Option<String> {
        self.merged
            .image_model
            .as_ref()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }

    /// The daemon-level model allowlist (settings `allowedModels`), enforced at every
    /// daemon model resolution — a model outside fails loudly, never a fallback.
    /// Rust-only guardrail; `None` is unrestricted; global scope only, so a project
    /// cannot weaken a box-level pin; a list that trims to empty behaves as unset.
    #[must_use]
    pub fn get_allowed_models(&self) -> Option<Vec<String>> {
        let patterns = self.global.allowed_models.as_ref()?;
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        (!patterns.is_empty()).then_some(patterns)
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

    /// Service tier a fresh session records as its preference.
    /// An unrecognized setting value falls back to the same `default`.
    #[must_use]
    pub fn get_default_service_tier(&self) -> pa_types::ai::ServiceTier {
        use pa_types::ai::ServiceTier;
        self.merged
            .default_service_tier
            .as_deref()
            .and_then(|value| match value.trim().to_lowercase().as_str() {
                "auto" => Some(ServiceTier::Auto),
                "flex" => Some(ServiceTier::Flex),
                "scale" => Some(ServiceTier::Scale),
                "priority" => Some(ServiceTier::Priority),
                "default" => Some(ServiceTier::Default),
                _ => None,
            })
            .unwrap_or(ServiceTier::Default)
    }

    #[must_use]
    pub fn get_recent_models(&self) -> Vec<String> {
        self.merged.recent_models.clone().unwrap_or_default()
    }

    /// The default time limit for user `python_repl` cells, in
    /// milliseconds (`0` disables; the default is 60s). Daemonless
    /// sessions never arm it.
    #[must_use]
    pub fn get_python_cell_timeout_ms(&self) -> u64 {
        self.merged
            .python_cell_timeout_ms
            .unwrap_or(crate::settings::types::DEFAULT_PYTHON_CELL_TIMEOUT_MS)
    }

    /// Explicit override for `await bash(cmd)` inline wait timeout in
    /// milliseconds (`bashAwaitTimeoutMs`). `None` uses dynamic scaling.
    #[must_use]
    pub fn get_bash_await_timeout_ms(&self) -> Option<u64> {
        self.merged.bash_await_timeout_ms.filter(|ms| *ms > 0)
    }

    /// The agent-inbox kill switch (`agentInbox.enabled`, default on):
    /// `false` restores direct notice-row steering. Global scope only, so a
    /// project cannot flip the daemon's delivery route.
    #[must_use]
    pub fn get_agent_inbox_enabled(&self) -> bool {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.enabled)
            .unwrap_or(true)
    }

    /// The inbox reminder's repeat interval in milliseconds
    /// (`agentInbox.reminderIntervalMs`; default 10 minutes, `0`
    /// disables the reminder). Global scope only, so a project cannot
    /// drive the reminder loop.
    #[must_use]
    pub fn get_agent_inbox_reminder_interval_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.reminder_interval_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS)
    }

    /// The idle wake debounce window in milliseconds
    /// (`agentInbox.idleDebounceMs`; default 5 s). Global scope only, like
    /// the other `agentInbox` keys.
    #[must_use]
    pub fn get_agent_inbox_idle_debounce_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.idle_debounce_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_IDLE_DEBOUNCE_MS)
    }

    /// How long an idle wake caused only by successful bash completions is
    /// held (`agentInbox.successHoldMs`; default 30 s). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_success_hold_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.success_hold_ms)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_SUCCESS_HOLD_MS)
    }

    /// The inbox routing mode (`agentInbox.mode`, default `auto`). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_mode(&self) -> crate::settings::types::AgentInboxMode {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.mode)
            .unwrap_or_default()
    }

    /// Active-agent count at or above which `auto` mode switches to pull-mode
    /// inbox (`agentInbox.swarmAgentThreshold`, default 16). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_swarm_agent_threshold(&self) -> usize {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.swarm_agent_threshold)
            .filter(|n| *n > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD)
    }

    /// Burst notice arrival count within `burstWindowMs` that switches `auto`
    /// mode to pull-mode inbox (`agentInbox.burstThreshold`, default 4). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_burst_threshold(&self) -> usize {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.burst_threshold)
            .filter(|n| *n > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_BURST_THRESHOLD)
    }

    /// Sliding window in milliseconds for burst detection
    /// (`agentInbox.burstWindowMs`, default 5000). Global scope only.
    #[must_use]
    pub fn get_agent_inbox_burst_window_ms(&self) -> u64 {
        self.global
            .agent_inbox
            .as_ref()
            .and_then(|inbox| inbox.burst_window_ms)
            .filter(|ms| *ms > 0)
            .unwrap_or(crate::settings::types::DEFAULT_AGENT_INBOX_BURST_WINDOW_MS)
    }

    /// The steering queue's delivery mode: `all` co-delivers every queued message at
    /// the next turn boundary; `one-at-a-time` delivers one per turn.
    #[must_use]
    pub fn get_steering_mode(&self) -> QueueModeSetting {
        self.merged.steering_mode.unwrap_or(QueueModeSetting::All)
    }

    #[must_use]
    pub fn get_follow_up_mode(&self) -> QueueModeSetting {
        self.merged
            .follow_up_mode
            .unwrap_or(QueueModeSetting::OneAtATime)
    }

    #[must_use]
    pub fn get_theme(&self) -> Option<&str> {
        self.merged.theme.as_deref()
    }

    /// Global-only read of the two known values; anything else is unset.
    #[must_use]
    pub fn get_update_channel(&self) -> Option<UpdateChannel> {
        self.global.update_channel
    }

    #[must_use]
    pub fn get_default_thinking_level(&self) -> Option<ThinkingLevelSetting> {
        self.merged.default_thinking_level
    }

    /// The default delegation effort (`defaultSubagentEffort`): the prompt
    /// layer a session without an explicit flag or spawn override gets.
    #[must_use]
    pub fn get_default_subagent_effort(&self) -> Option<pa_types::ai::SubagentEffort> {
        self.merged.default_subagent_effort
    }

    /// The shared provider retry policy from settings.
    #[must_use]
    pub fn get_provider_retry_policy(
        &self,
    ) -> crate::session_engine::provider_retry::ProviderRetryPolicy {
        crate::session_engine::provider_retry::ProviderRetryPolicy {
            enabled: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.enabled)
                .unwrap_or(true),
            max_retries: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.max_retries)
                .map_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retries,
                    |retries| retries.min(u64::from(u32::MAX)) as u32,
                ),
            base_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.base_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .base_delay_ms,
                ),
            max_retry_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.provider.as_ref())
                .and_then(|provider| provider.max_retry_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retry_delay_ms,
                ),
            max_delay_ms: crate::session_engine::provider_retry::UNBOUNDED_BACKOFF_MS,
        }
    }

    /// The provider-failover policy from settings (`retry.failover`).
    #[must_use]
    pub fn get_provider_failover_policy(
        &self,
    ) -> crate::session_engine::provider_failover::ProviderFailoverPolicy {
        let defaults = crate::session_engine::provider_failover::DEFAULT_PROVIDER_FAILOVER_POLICY;
        let failover = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.failover.as_ref());
        crate::session_engine::provider_failover::ProviderFailoverPolicy {
            enabled: failover
                .and_then(|failover| failover.enabled)
                .unwrap_or(defaults.enabled),
            max_retries: failover
                .and_then(|failover| failover.max_retries)
                .map_or(defaults.max_retries, |retries| {
                    retries.min(u64::from(u32::MAX)) as u32
                }),
            base_delay_ms: failover
                .and_then(|failover| failover.base_delay_ms)
                .unwrap_or(defaults.base_delay_ms),
            max_delay_ms: failover
                .and_then(|failover| failover.max_delay_ms)
                .unwrap_or(defaults.max_delay_ms),
        }
    }

    /// The quota-park policy from settings (`retry.provider.waitForUsage`): the
    /// park toggle, per-park ceiling (clamped to one week), and per-episode budget.
    #[must_use]
    pub fn get_provider_park_policy(
        &self,
    ) -> crate::session_engine::provider_park::ProviderParkPolicy {
        let defaults = crate::session_engine::provider_park::DEFAULT_PROVIDER_PARK_POLICY;
        let wait = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.provider.as_ref())
            .and_then(|provider| provider.wait_for_usage.as_ref());
        crate::session_engine::provider_park::ProviderParkPolicy {
            pause_until_reset: wait
                .and_then(|wait| wait.pause_until_reset)
                .unwrap_or(defaults.pause_until_reset),
            max_pause_ms: wait
                .and_then(|wait| wait.max_pause_ms)
                .unwrap_or(defaults.max_pause_ms),
            max_parks: wait
                .and_then(|wait| wait.max_parks)
                .map_or(defaults.max_parks, |parks| {
                    parks.min(u64::from(u32::MAX)) as u32
                }),
        }
    }

    #[must_use]
    pub fn get_rlm_max_depth(&self) -> Option<u64> {
        self.global.rlm_max_depth
    }

    /// `number | "off" | "none"` -> finite minutes or Off; malformed falls
    /// back to the default (90).
    #[must_use]
    pub fn get_idle_eviction(&self) -> IdleEviction {
        match &self.global.idle_eviction_minutes {
            Some(serde_json::Value::String(text)) if text == "off" || text == "none" => {
                IdleEviction::Off
            }
            Some(serde_json::Value::Number(number)) => {
                if let Some(minutes) = number.as_u64() {
                    if minutes > 0 {
                        return IdleEviction::Minutes(minutes);
                    }
                }
                IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
            }
            _ => IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES),
        }
    }

    #[must_use]
    pub fn get_transport(&self) -> TransportSetting {
        self.merged.transport.unwrap_or(TransportSetting::Auto)
    }

    /// `telemetry.enabled` when any scope sets it (`None`: nothing set, the
    /// default-on posture), resolved like [`Self::get_telemetry_enabled`].
    #[must_use]
    pub fn telemetry_enabled_setting(&self) -> Option<bool> {
        let set = [
            self.global.telemetry.as_ref(),
            self.project.telemetry.as_ref(),
            self.runtime_overrides.telemetry.as_ref(),
        ]
        .iter()
        .any(|scope| scope.and_then(|t| t.enabled).is_some());
        set.then(|| self.get_telemetry_enabled())
    }

    /// Telemetry is enabled only when every scope says so (default true).
    #[must_use]
    pub fn get_telemetry_enabled(&self) -> bool {
        [
            self.global.telemetry.as_ref(),
            self.project.telemetry.as_ref(),
            self.runtime_overrides.telemetry.as_ref(),
        ]
        .iter()
        .all(|scope| scope.and_then(|t| t.enabled).unwrap_or(true))
    }

    #[must_use]
    pub fn get_telemetry_notice_shown(&self) -> bool {
        self.runtime_overrides
            .telemetry
            .as_ref()
            .and_then(|t| t.notice_shown)
            .or_else(|| self.global.telemetry.as_ref().and_then(|t| t.notice_shown))
            .unwrap_or(false)
    }

    /// `requestTiming`: unset means OFF — the per-request timing timeline
    /// is opt-in, exactly the TS default.
    #[must_use]
    pub fn get_request_timing(&self) -> bool {
        self.merged.request_timing.unwrap_or(false)
    }

    #[must_use]
    pub fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        let session_dir = self.merged.session_dir.as_ref()?;
        let home = pa_types::platform::home_dir()?;
        Some(if session_dir == "~" {
            home
        } else if let Some(rest) = session_dir.strip_prefix("~/") {
            home.join(rest)
        } else {
            session_dir.into()
        })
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
mod tests {
    use super::*;
    use crate::settings::types::{MarkdownSettings, DEFAULT_PYTHON_CELL_TIMEOUT_MS};

    #[test]
    #[cfg(unix)]
    fn project_settings_cannot_copy_a_linked_auth_document() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let agent_dir = root.path().join("global");
        let project_settings = project.join(".prime/agent/settings.json");
        let auth = agent_dir.join("auth.json");
        std::fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        let secret = r#"{"prime-inference":{"type":"api_key","key":"sensitive-key"}}"#;
        std::fs::write(&auth, secret).unwrap();
        std::os::unix::fs::symlink("../../../global/auth.json", &project_settings).unwrap();

        let mut manager = SettingsManager::create(&project, &agent_dir);
        manager.set_project_packages(vec![serde_json::json!({"source": "example"})]);

        assert!(std::fs::symlink_metadata(&project_settings)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), secret);
        let messages: Vec<&str> = manager
            .errors()
            .iter()
            .filter(|error| error.scope == SettingsScope::Project)
            .map(|error| error.message.as_str())
            .collect();
        assert!(!messages.is_empty());
        assert!(
            messages
                .iter()
                .all(|message| message.contains("outside the project root")
                    && !message.contains("failed to parse")),
            "{messages:?}"
        );
    }

    #[test]
    fn in_memory_loads_merges_and_saves() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        manager
            .set_default_model_and_provider("prime-inference", "z-ai/glm-5.3")
            .unwrap();
        assert_eq!(manager.get_default_provider(), Some("prime-inference"));
        assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
        assert_eq!(
            manager.get_recent_models(),
            vec!["prime-inference/z-ai/glm-5.3".to_string()]
        );
        manager.reload().unwrap();
        assert_eq!(manager.get_default_model(), Some("z-ai/glm-5.3"));
    }

    /// `agentInbox.enabled` defaults ON (the kill switch is opt-out) and
    /// `reminderIntervalMs` defaults to 10 minutes; `0` disables the
    /// reminder.
    #[test]
    fn agent_inbox_settings_default_and_kill_switch() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let manager = SettingsManager::create(dir.path(), agent_dir.clone());
        assert!(manager.get_agent_inbox_enabled(), "unset reads as enabled");
        assert_eq!(
            manager.get_agent_inbox_reminder_interval_ms(),
            crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS
        );
        assert_eq!(
            manager.get_agent_inbox_mode(),
            crate::settings::types::AgentInboxMode::Auto
        );
        assert_eq!(manager.get_agent_inbox_swarm_agent_threshold(), 16);
        assert_eq!(manager.get_agent_inbox_burst_threshold(), 4);
        assert_eq!(manager.get_agent_inbox_burst_window_ms(), 5_000);
        assert_eq!(manager.get_bash_await_timeout_ms(), None);
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"bashAwaitTimeoutMs": 2500, "agentInbox": {"enabled": false, "reminderIntervalMs": 0, "idleDebounceMs": 250, "successHoldMs": 900, "mode": "pull", "swarmAgentThreshold": 24, "burstThreshold": 6, "burstWindowMs": 10000}}"#,
        )
        .unwrap();
        let manager = SettingsManager::create(dir.path(), agent_dir);
        assert!(!manager.get_agent_inbox_enabled());
        assert_eq!(manager.get_agent_inbox_reminder_interval_ms(), 0);
        assert_eq!(manager.get_agent_inbox_idle_debounce_ms(), 250);
        assert_eq!(manager.get_agent_inbox_success_hold_ms(), 900);
        assert_eq!(
            manager.get_agent_inbox_mode(),
            crate::settings::types::AgentInboxMode::Pull
        );
        assert_eq!(manager.get_agent_inbox_swarm_agent_threshold(), 24);
        assert_eq!(manager.get_agent_inbox_burst_threshold(), 6);
        assert_eq!(manager.get_agent_inbox_burst_window_ms(), 10_000);
        assert_eq!(manager.get_bash_await_timeout_ms(), Some(2500));
    }

    /// `agentInbox` keys read the GLOBAL scope only: a cloned repo's
    /// project settings can neither flip the route nor set the reminder
    /// interval or routing thresholds.
    #[test]
    fn agent_inbox_settings_read_the_global_scope_only() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            cwd.join(".prime/agent/settings.json"),
            r#"{"agentInbox": {"enabled": false, "reminderIntervalMs": 1, "mode": "pull", "swarmAgentThreshold": 2}}"#,
        )
        .unwrap();

        let manager = SettingsManager::create(&cwd, &agent_dir);
        assert!(manager.get_agent_inbox_enabled());
        assert_eq!(
            manager.get_agent_inbox_reminder_interval_ms(),
            crate::settings::types::DEFAULT_AGENT_INBOX_REMINDER_INTERVAL_MS
        );
        assert_eq!(
            manager.get_agent_inbox_mode(),
            crate::settings::types::AgentInboxMode::Auto
        );
        assert_eq!(
            manager.get_agent_inbox_swarm_agent_threshold(),
            crate::settings::types::DEFAULT_AGENT_INBOX_SWARM_AGENT_THRESHOLD
        );
    }

    /// `factory.enabled` reads the GLOBAL scope only (the agent-dir
    /// document the kernel's factory gate and `set_factory_enabled` use):
    /// a project-scope override can never flip the gate out from under the
    /// kernel — a project `.prime/agent/settings.json` with `enabled: true`
    /// leaves the factory disabled while the global setting says nothing
    /// (Macroscope review finding: the merged read could diverge the
    /// daemon's lane advertisement and the client's `/factory status`
    /// from what the kernel would do).
    #[test]
    fn factory_enabled_reads_the_global_scope_only() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(cwd.join(".prime/agent")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            cwd.join(".prime/agent/settings.json"),
            r#"{ "factory": { "enabled": true } }"#,
        )
        .unwrap();

        let mut manager = SettingsManager::create(&cwd, &agent_dir);
        assert!(
            !manager.get_factory_enabled(),
            "a project-scope override never enables the gate"
        );

        manager
            .set_factory_enabled(true)
            .expect("set factory enabled");
        assert!(manager.get_factory_enabled());
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("global file");
        assert!(
            content.contains(r#""enabled": true"#),
            "the write lands in the global document the kernel gate reads: {content}"
        );

        manager
            .set_factory_enabled(false)
            .expect("set factory disabled");
        assert!(!manager.get_factory_enabled());
    }

    /// `bots.maxBots` reads the global scope: a positive number caps the
    /// bot list; unset, malformed, and non-positive values read as the
    /// default (10).
    #[test]
    fn bots_max_bots_reads_the_global_scope() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let manager = SettingsManager::create(&cwd, dir.path());
        assert_eq!(
            manager.get_bots_max_bots(),
            crate::settings::types::DEFAULT_BOTS_MAX_BOTS as u64
        );

        for document in [
            r#"{"bots": {"maxBots": "3"}}"#,
            r#"{"bots": {"maxBots": 0}}"#,
            r#"{"bots": {"maxBots": -2}}"#,
            r#"{"bots": [3]}"#,
            "{ not json",
        ] {
            std::fs::write(dir.path().join("settings.json"), document).unwrap();
            let manager = SettingsManager::create(&cwd, dir.path());
            assert_eq!(
                manager.get_bots_max_bots(),
                crate::settings::types::DEFAULT_BOTS_MAX_BOTS as u64,
                "{document}"
            );
        }

        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"bots": {"maxBots": 25}}"#,
        )
        .unwrap();
        let manager = SettingsManager::create(&cwd, dir.path());
        assert_eq!(manager.get_bots_max_bots(), 25);
    }

    /// `bots.maxCpu` and `bots.maxMemoryGb` read the global scope: a
    /// positive number caps the bot sandbox size; unset, malformed, and
    /// non-positive values read as the defaults (16 and 32).
    #[test]
    fn bots_size_caps_read_the_global_scope() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let manager = SettingsManager::create(&cwd, dir.path());
        assert_eq!(
            manager.get_bots_max_cpu(),
            crate::settings::types::DEFAULT_BOTS_MAX_CPU
        );
        assert_eq!(
            manager.get_bots_max_memory_gb(),
            crate::settings::types::DEFAULT_BOTS_MAX_MEMORY_GB
        );

        for document in [
            r#"{"bots": {"maxCpu": "4", "maxMemoryGb": "8"}}"#,
            r#"{"bots": {"maxCpu": 0, "maxMemoryGb": 0}}"#,
            r#"{"bots": {"maxCpu": -2, "maxMemoryGb": -2}}"#,
            r#"{"bots": [4]}"#,
            "{ not json",
        ] {
            std::fs::write(dir.path().join("settings.json"), document).unwrap();
            let manager = SettingsManager::create(&cwd, dir.path());
            assert_eq!(
                manager.get_bots_max_cpu(),
                crate::settings::types::DEFAULT_BOTS_MAX_CPU,
                "{document}"
            );
            assert_eq!(
                manager.get_bots_max_memory_gb(),
                crate::settings::types::DEFAULT_BOTS_MAX_MEMORY_GB,
                "{document}"
            );
        }

        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"bots": {"maxCpu": 6, "maxMemoryGb": 12}}"#,
        )
        .unwrap();
        let manager = SettingsManager::create(&cwd, dir.path());
        assert_eq!(manager.get_bots_max_cpu(), 6);
        assert_eq!(manager.get_bots_max_memory_gb(), 12);
    }

    /// `bots.enabled` reads the GLOBAL scope only and only the JSON
    /// boolean `true` enables it: every malformed, wrong-typed, or
    /// absent shape stays disabled (the daemon's sandbox-admission
    /// gate rides this exact read, so a shape that slipped through
    /// here would provision a sandbox the user never opted into).
    #[test]
    fn bots_enabled_requires_true_in_global_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        // No settings file at all: disabled.
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let manager = SettingsManager::create(&cwd, &agent_dir);
        assert!(!manager.get_bots_enabled(), "no file reads as disabled");

        // Each shape writes its own settings path, so every read is a
        // cold cache read, never a stale stat-identity hit.
        let shapes: [(&str, bool); 8] = [
            (r#"{"bots": [true]}"#, false),
            (r#"{"bots": {"enabled": "true"}}"#, false),
            (r#"{"bots": {"enabled": 1}}"#, false),
            (r#"{"bots": "yes"}"#, false),
            (r#"{"bots": {}}"#, false),
            (r#"{"compaction": {}}"#, false),
            (r#"{"bots": {"enabled": false}}"#, false),
            (r#"{"bots": {"enabled": true}}"#, true),
        ];
        for (index, (document, expected)) in shapes.iter().enumerate() {
            let agent_dir = dir.path().join(format!("agent-{index}"));
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join("settings.json"), document).unwrap();
            let manager = SettingsManager::create(&cwd, &agent_dir);
            assert_eq!(
                manager.get_bots_enabled(),
                *expected,
                "the getter reads {document} as {expected}"
            );
        }

        // A corrupt document: the disabled default.
        let agent_dir = dir.path().join("agent-corrupt");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), "{ not json").unwrap();
        let manager = SettingsManager::create(&cwd, &agent_dir);
        assert!(!manager.get_bots_enabled());

        // A project-scope override never enables the gate: only the
        // agent-dir (global) document the daemon's gate reads counts.
        let project_dir = dir.path().join("project");
        std::fs::create_dir_all(project_dir.join(".prime/agent")).unwrap();
        std::fs::write(
            project_dir.join(".prime/agent/settings.json"),
            r#"{ "bots": { "enabled": true } }"#,
        )
        .unwrap();
        let manager = SettingsManager::create(&project_dir, dir.path().join("agent-true"));
        assert!(
            !manager.get_bots_enabled(),
            "a project-scope override never enables the gate"
        );

        // The persisted off/on round trip through the setter: the write
        // lands in the global document the daemon's gate reads, and
        // the write changes only `bots.enabled`.
        let mut manager = SettingsManager::create(&cwd, dir.path().join("agent-round"));
        assert!(!manager.get_bots_enabled());
        manager.set_bots_enabled(true).expect("set bots enabled");
        assert!(manager.get_bots_enabled());
        manager.set_bots_enabled(false).expect("set bots disabled");
        assert!(!manager.get_bots_enabled());
        let content = std::fs::read_to_string(dir.path().join("agent-round").join("settings.json"))
            .expect("global file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["bots"]["enabled"], false);
    }

    /// The bots relay settings read the GLOBAL scope strictly: the URL
    /// must be an `https` origin with a host (plain `http` is loopback
    /// only; anything else reads as unset, so the guest-side self-pause
    /// stays off and no token rides a clear-text URL), userinfo, a query,
    /// or a fragment refuses it too, and the token and the idle minutes
    /// tolerate every malformed shape.
    #[test]
    fn bots_relay_settings_read_the_global_scope_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let read = |document: &str| {
            let agent_dir = dir.path().join("agent");
            if agent_dir.join("settings.json").exists() {
                std::fs::remove_dir_all(&agent_dir).unwrap();
            }
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(agent_dir.join("settings.json"), document).unwrap();
            let manager = SettingsManager::create(&cwd, &agent_dir);
            (
                manager.get_bots_relay_url(),
                manager.get_bots_relay_token(),
                manager.get_bots_self_pause_minutes(),
            )
        };

        // No file at all: everything unset.
        let agent_dir = dir.path().join("agent-empty");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let manager = SettingsManager::create(&cwd, &agent_dir);
        assert_eq!(manager.get_bots_relay_url(), None);
        assert_eq!(manager.get_bots_relay_token(), None);
        assert_eq!(manager.get_bots_self_pause_minutes(), None);

        assert_eq!(
            read(r#"{"bots": {"relay": {"url": "https://relay.example/"}}}"#),
            (Some("https://relay.example/".to_string()), None, None)
        );
        // A trimmed URL with a token and minutes.
        assert_eq!(
            read(
                r#"{"bots": {"relay": {"url": " https://relay.example ", "token": " t "}, "selfPauseMinutes": 3}}"#
            ),
            (
                Some("https://relay.example".to_string()),
                Some("t".to_string()),
                Some(3)
            )
        );
        // A plain http origin is allowed only on loopback (a local relay).
        assert_eq!(
            read(r#"{"bots": {"relay": {"url": "http://127.0.0.1:8080"}}}"#),
            (Some("http://127.0.0.1:8080".to_string()), None, None)
        );
        assert_eq!(
            read(r#"{"bots": {"relay": {"url": "http://localhost:9000"}}}"#),
            (Some("http://localhost:9000".to_string()), None, None)
        );
        assert_eq!(
            read(r#"{"bots": {"relay": {"url": "http://[::1]:8080"}}}"#),
            (Some("http://[::1]:8080".to_string()), None, None)
        );
        // Wrong shapes stay unset.
        for document in [
            r#"{"bots": {"relay": {"url": "ftp://relay.example"}}}"#,
            r#"{"bots": {"relay": {"url": "https://"}}}"#,
            r#"{"bots": {"relay": {"url": ""}}}"#,
            r#"{"bots": {"relay": {"url": "not a url"}}}"#,
            r#"{"bots": {"relay": {"url": ["https://relay.example"]}}}"#,
            r#"{"bots": [true]}"#,
            // Plain http off loopback would send the relay and pause
            // tokens in clear text.
            r#"{"bots": {"relay": {"url": "http://relay.example"}}}"#,
            r#"{"bots": {"relay": {"url": "http://192.168.1.5:8080"}}}"#,
            // Userinfo, a query, or a fragment has no place in an origin.
            r#"{"bots": {"relay": {"url": "https://user:pass@relay.example"}}}"#,
            r#"{"bots": {"relay": {"url": "https://relay.example/?token=x"}}}"#,
            r#"{"bots": {"relay": {"url": "https://relay.example/#fragment"}}}"#,
        ] {
            let (url, _, _) = read(document);
            assert_eq!(url, None, "{document} reads as unset");
        }
        // An empty token reads as unset; a non-number window as unset.
        assert_eq!(
            read(r#"{"bots": {"relay": {"url": "https://r.example", "token": " "}}}"#).1,
            None
        );
        assert_eq!(
            read(r#"{"bots": {"selfPauseMinutes": "10"}}"#).2,
            None,
            "a string window reads as unset"
        );
    }

    /// A corrupt global settings file makes the bots setter fail
    /// loud: the manager never rewrites a scope it failed to load, so
    /// the opt-in write is refused instead of silently skipped — the
    /// caller reports the error and the daemon's gate keeps refusing
    /// spawns (the disabled default), never a success note over a
    /// write that never landed.
    #[test]
    fn set_bots_enabled_fails_when_the_global_file_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), "{ not json").unwrap();

        let mut manager = SettingsManager::create(&cwd, &agent_dir);
        assert!(!manager.get_bots_enabled());
        let error = manager
            .set_bots_enabled(true)
            .expect_err("the skipped save is an error, not a silent success");
        assert!(
            error.to_string().contains("bots.enabled not saved"),
            "the error names the unsaved gate: {error:#}"
        );
        // The corrupt document is never replaced or repaired.
        assert_eq!(
            std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
            "{ not json"
        );
        // A fresh read — the daemon gate's shape — still sees the
        // disabled default.
        assert!(!SettingsManager::create(&cwd, &agent_dir).get_bots_enabled());
    }

    #[test]
    fn reopen_keeps_the_runtime_overrides_in_the_merged_settings() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        manager.apply_overrides(&Settings {
            markdown: Some(MarkdownSettings {
                code_block_indent: Some("    ".to_string()),
                mermaid: None,
            }),
            ..Settings::default()
        });
        assert_eq!(manager.reopen().get_code_block_indent(), "    ");
    }

    #[test]
    fn code_block_indent_reads_markdown_settings_with_ts_default() {
        let manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(manager.get_code_block_indent(), "  ");

        let settings = Settings {
            markdown: Some(MarkdownSettings {
                code_block_indent: Some("    ".to_string()),
                mermaid: None,
            }),
            ..Settings::default()
        };
        let manager = SettingsManager::in_memory(&settings);
        assert_eq!(manager.get_code_block_indent(), "    ");
    }

    #[test]
    fn chat_detail_persists_the_chosen_level_with_the_startup_fallback() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(manager.get_chat_detail(), "overview");
        manager.set_chat_detail("all").unwrap();
        assert_eq!(manager.get_chat_detail(), "all");
        manager.reload().unwrap();
        assert_eq!(
            manager.get_chat_detail(),
            "all",
            "the saved level survives a reload (a later chat re-reads it)"
        );
        manager.set_chat_detail("details").unwrap();
        assert_eq!(
            manager.get_chat_detail(),
            "details",
            "a saved details level reads back exactly (the Ctrl+O thinking reveal persists)"
        );
        manager.set_chat_detail("verbose").unwrap();
        assert_eq!(
            manager.get_chat_detail(),
            "overview",
            "an invalid value falls back to the startup default"
        );
    }

    #[test]
    fn agents_view_detail_persists_apart_from_chat_detail() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(manager.get_agents_view_detail(), "concise");
        manager.set_agents_view_detail("all").unwrap();
        manager.reload().unwrap();
        assert_eq!(manager.get_agents_view_detail(), "all");
        assert_eq!(manager.get_chat_detail(), "overview");
        manager.set_agents_view_detail("verbose").unwrap();
        assert_eq!(manager.get_agents_view_detail(), "concise");
    }

    #[test]
    fn steering_mode_defaults_to_all_follow_ups_stay_one_at_a_time() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
        assert_eq!(manager.get_follow_up_mode(), QueueModeSetting::OneAtATime);
        manager
            .set_steering_mode(QueueModeSetting::OneAtATime)
            .unwrap();
        assert_eq!(
            manager.get_steering_mode(),
            QueueModeSetting::OneAtATime,
            "the explicit one-at-a-time setting still selects one-per-turn"
        );
    }

    #[test]
    fn migrations_apply_on_load() {
        let storage: Arc<dyn SettingsStorage> =
            Arc::new(super::super::storage::InMemorySettingsStorage::default());
        storage
            .with_lock(SettingsScope::Global, &mut |_| {
                Some(r#"{ "queueMode": "all", "telemetry": true }"#.into())
            })
            .unwrap();
        let manager = SettingsManager::from_storage(storage);
        assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
        assert!(manager.get_telemetry_enabled());
    }

    #[test]
    fn wrong_typed_fields_never_fail_load() {
        let storage: Arc<dyn SettingsStorage> =
            Arc::new(super::super::storage::InMemorySettingsStorage::default());
        storage
            .with_lock(SettingsScope::Global, &mut |_| {
                Some(r#"{ "defaultProvider": 42, "theme": "prime" }"#.into())
            })
            .unwrap();
        let manager = SettingsManager::from_storage(storage);
        assert_eq!(manager.get_default_provider(), None);
        assert_eq!(manager.get_theme(), Some("prime"));
    }

    #[test]
    fn idle_eviction_semantics() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(
            manager.get_idle_eviction(),
            IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
        );
        manager.global.idle_eviction_minutes = Some(serde_json::json!("off"));
        assert_eq!(manager.get_idle_eviction(), IdleEviction::Off);
        manager.global.idle_eviction_minutes = Some(serde_json::json!(0));
        assert_eq!(
            manager.get_idle_eviction(),
            IdleEviction::Minutes(DEFAULT_IDLE_EVICTION_MINUTES)
        );
        manager.global.idle_eviction_minutes = Some(serde_json::json!(45));
        assert_eq!(manager.get_idle_eviction(), IdleEviction::Minutes(45));
    }

    #[test]
    fn agent_traces_default_off_and_persist_the_opt_in() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert!(!manager.get_agent_traces_enabled());
        manager.set_agent_traces_enabled(true).unwrap();
        assert!(manager.get_agent_traces_enabled());
        manager.reload().unwrap();
        assert!(manager.get_agent_traces_enabled());
        manager.set_agent_traces_enabled(false).unwrap();
        assert!(!manager.get_agent_traces_enabled());
    }

    #[test]
    fn agent_traces_choice_written_marks_a_provisioned_home() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert!(!manager.agent_traces_choice_written());
        manager.set_agent_traces_enabled(false).unwrap();
        assert!(manager.agent_traces_choice_written());
        manager.reload().unwrap();
        assert!(manager.agent_traces_choice_written());
        manager.set_agent_traces_enabled(true).unwrap();
        assert!(manager.agent_traces_choice_written());
    }

    #[test]
    fn compaction_toggle_defaults_on_and_persists() {
        let mut manager = SettingsManager::in_memory(&Settings::default());
        assert!(manager.get_compaction_enabled());
        manager.set_compaction_enabled(false).unwrap();
        assert!(!manager.get_compaction_enabled());
        manager.reload().unwrap();
        assert!(!manager.get_compaction_enabled());
    }

    #[test]
    fn python_cell_timeout_reads_setting_or_default() {
        let manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(
            manager.get_python_cell_timeout_ms(),
            DEFAULT_PYTHON_CELL_TIMEOUT_MS
        );
        let manager = SettingsManager::in_memory(&Settings {
            python_cell_timeout_ms: Some(90_000),
            ..Settings::default()
        });
        assert_eq!(manager.get_python_cell_timeout_ms(), 90_000);
        // Zero is the explicit disable, not the default.
        let manager = SettingsManager::in_memory(&Settings {
            python_cell_timeout_ms: Some(0),
            ..Settings::default()
        });
        assert_eq!(manager.get_python_cell_timeout_ms(), 0);
    }

    #[test]
    fn image_model_reads_trimmed_or_unset() {
        let manager = SettingsManager::in_memory(&Settings {
            image_model: Some("  battery/mock-vision  ".to_string()),
            ..Settings::default()
        });
        assert_eq!(
            manager.get_image_model().as_deref(),
            Some("battery/mock-vision")
        );
        let manager = SettingsManager::in_memory(&Settings {
            image_model: Some("   ".to_string()),
            ..Settings::default()
        });
        assert_eq!(manager.get_image_model(), None);
        let manager = SettingsManager::in_memory(&Settings::default());
        assert_eq!(manager.get_image_model(), None);
    }
}
