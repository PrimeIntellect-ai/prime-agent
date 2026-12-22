//! The client-settings seam: pa-tui depends on pa-types only, so
//! interactive commands that read or persist user settings call this
//! trait; the composition root (pa-cli) implements it over the real
//! settings manager. Setters persist the global scope.

use anyhow::Result;

pub trait ClientSettings: Send + Sync {
    /// Re-read the settings files so `/reload` picks up external edits;
    /// implementations that cache parsed settings replace the cached copy.
    /// Runs off the UI thread.
    fn reload_settings(&self) {}

    /// Master harness refinement switch, enabled by default.
    fn harness_refinements(&self) -> bool {
        true
    }
    /// Persist the master harness refinement switch.
    ///
    /// # Errors
    /// Returns an error if the settings store fails or is unavailable.
    fn set_harness_refinements(&self, _enabled: bool) -> Result<()> {
        anyhow::bail!("Harness refinement settings are unavailable")
    }

    /// `agentsViewDetail` (`concise`/`details`/`all`; default `concise`): the
    /// agents-view row mode, independent of `chatDetail`.
    fn agents_view_detail(&self) -> String {
        "concise".to_string()
    }
    /// Persist the agents-view row mode globally.
    ///
    /// # Errors
    /// Returns an error if the settings store fails or is unavailable.
    fn set_agents_view_detail(&self, _mode: &str) -> Result<()> {
        anyhow::bail!("Agents view settings are unavailable")
    }

    /// `webSearchProvider` (`serper`/`eco`; default `serper`): the service the
    /// websearch skill queries in new sessions.
    fn web_search_provider(&self) -> String {
        "serper".to_string()
    }
    /// Persist the web search provider globally.
    ///
    /// # Errors
    /// Returns an error for an unknown provider or a failed or unavailable store.
    fn set_web_search_provider(&self, _provider: &str) -> Result<()> {
        anyhow::bail!("Web search settings are unavailable")
    }

    /// Automatic compaction percentage ceiling; output headroom may trigger earlier.
    fn compaction_threshold_percent(&self) -> f64;
    /// Persist the percentage globally.
    ///
    /// # Errors
    /// Returns an error for invalid percentages or failed persistence.
    fn set_compaction_threshold_percent(&self, percent: f64) -> Result<()>;
    /// `theme` (TS `getTheme`/`setTheme`).
    fn theme(&self) -> Option<String>;
    /// Resolved custom theme paths (highest-to-lowest precedence). Implementations
    /// may return a cached snapshot so UI previews stay non-blocking. Defaults to
    /// empty (built-ins only).
    fn theme_context(&self) -> crate::theme::ThemeLoadContext {
        crate::theme::ThemeLoadContext::default()
    }
    /// Return an already-cached custom theme context without blocking on
    /// filesystem or package resolution (`None` on a cold cache).
    fn cached_theme_context(&self) -> Option<crate::theme::ThemeLoadContext> {
        Some(self.theme_context())
    }
    /// Re-resolve custom theme paths from disk/packages and refresh any cache.
    /// Intended for off-thread calls on `/settings` open and `/reload`.
    fn refresh_theme_context(&self) -> crate::theme::ThemeLoadContext {
        self.theme_context()
    }
    /// Persists `theme` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_theme(&self, theme: &str) -> Result<()>;
    /// `terminal.showImages` (TS default true).
    fn show_images(&self) -> bool;
    /// Persists `terminal.showImages` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_show_images(&self, enabled: bool) -> Result<()>;
    /// `terminal.clearOnShrink` (TS default false).
    fn clear_on_shrink(&self) -> bool;
    /// Persists `terminal.clearOnShrink` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_clear_on_shrink(&self, enabled: bool) -> Result<()>;
    /// `terminal.showTerminalProgress` (TS default false).
    fn show_terminal_progress(&self) -> bool;
    /// Persists `terminal.showTerminalProgress` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_show_terminal_progress(&self, enabled: bool) -> Result<()>;
    /// `images.autoResize` (TS default true).
    fn image_auto_resize(&self) -> bool;
    /// Persists `images.autoResize` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_image_auto_resize(&self, enabled: bool) -> Result<()>;
    /// `images.blockImages` (TS default false).
    fn block_images(&self) -> bool;
    /// Persists `images.blockImages` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_block_images(&self, blocked: bool) -> Result<()>;
    /// `imageModel` ("provider/model-id" or a bare id; unset by default),
    /// read-only for the paste-time hint.
    fn image_model(&self) -> Option<String>;
    /// `enableSkillCommands` (TS default true).
    fn enable_skill_commands(&self) -> bool;
    /// Persists `enableSkillCommands` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_enable_skill_commands(&self, enabled: bool) -> Result<()>;
    /// `enableBuiltinSkills` (TS default true).
    fn enable_builtin_skills(&self) -> bool;
    /// Persists `enableBuiltinSkills` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_enable_builtin_skills(&self, enabled: bool) -> Result<()>;
    /// `showHardwareCursor` (TS default false).
    fn show_hardware_cursor(&self) -> bool;
    /// Persists `showHardwareCursor` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_show_hardware_cursor(&self, enabled: bool) -> Result<()>;
    /// `emojiShortcodes` (default true).
    fn emoji_shortcodes(&self) -> bool {
        true
    }
    /// Persists `emojiShortcodes` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails or is unavailable.
    fn set_emoji_shortcodes(&self, _enabled: bool) -> Result<()> {
        anyhow::bail!("Emoji shortcode settings are unavailable")
    }
    /// `editorPaddingX` (TS default 0).
    fn editor_padding_x(&self) -> u64;
    /// Persists `editorPaddingX` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_editor_padding_x(&self, padding: u64) -> Result<()>;
    /// `autocompleteMaxVisible` (TS default 5).
    fn autocomplete_max_visible(&self) -> u64;
    /// Persists `autocompleteMaxVisible` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_autocomplete_max_visible(&self, max_visible: u64) -> Result<()>;
    /// `quietStartup` (TS default false).
    fn quiet_startup(&self) -> bool;
    /// Persists `quietStartup` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_quiet_startup(&self, quiet: bool) -> Result<()>;
    /// `idleEvictionMinutes` wire form (a number or `off`).
    fn idle_eviction_minutes(&self) -> String;
    /// Persists the `idleEvictionMinutes` wire form to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_idle_eviction_minutes(&self, value: &str) -> Result<()>;
    /// `markdown.mermaid` (`off`/`final`/`streaming`).
    fn mermaid_rendering_mode(&self) -> String;
    /// Persists `markdown.mermaid` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_mermaid_rendering_mode(&self, mode: &str) -> Result<()>;
    /// `treeFilterMode` (`default`/`no-tools`/`user-only`/`labeled-only`/`all`).
    fn tree_filter_mode(&self) -> String;
    /// Persists `treeFilterMode` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_tree_filter_mode(&self, mode: &str) -> Result<()>;
    /// `defaultServiceTier` (default "default"): the wire name of the
    /// persisted default tier.
    fn default_service_tier(&self) -> String;
    /// Persists the wire name to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the tier name is not a known service tier or
    /// the settings store fails.
    fn set_default_service_tier(&self, tier: &str) -> Result<()>;
    /// `factory.enabled` (the agent factory's opt-in gate; unset reads
    /// as disabled).
    fn factory_enabled(&self) -> bool;
    /// Persists `factory.enabled` to the global scope — the same shared
    /// settings key the daemon's `factory_activity` lane advertisement
    /// and the kernel's factory gate read.
    ///
    /// # Errors
    ///
    /// Returns an error when opening or persisting the settings store
    /// fails.
    fn set_factory_enabled(&self, enabled: bool) -> Result<()>;
    /// `bots.enabled` (the hosted-sandbox spawn opt-in; unset reads
    /// as disabled).
    fn bots_enabled(&self) -> bool;
    /// Persists `bots.enabled` to the global scope — the same shared
    /// settings key the daemon's sandbox-admission gate reads.
    ///
    /// # Errors
    ///
    /// Returns an error when opening or persisting the settings store
    /// fails.
    fn set_bots_enabled(&self, enabled: bool) -> Result<()>;
    /// `chatDetail` (`overview`/`details`/`all`; TS #2709 default
    /// `details`): the conversation-detail level the chat starts at.
    /// `chatDetail` (`overview`/`details`/`all`; the default reads as
    /// `overview`, the collapse mode): the conversation-detail level the
    /// chat starts at.
    fn chat_detail(&self) -> String;
    /// Persists `chatDetail` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_chat_detail(&self, detail: &str) -> Result<()>;
    /// `warnings.anthropicExtraUsage` (TS default true).
    fn warnings_anthropic_extra_usage(&self) -> bool;
    /// Persists `warnings.anthropicExtraUsage` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_warnings_anthropic_extra_usage(&self, enabled: bool) -> Result<()>;
    /// `updateChannel` (`stable`/`nightly`; unset infers the channel from
    /// the running version).
    fn update_channel(&self) -> Option<String>;
    /// Persists `updateChannel` to the global scope.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the settings store fails.
    fn set_update_channel(&self, channel: &str) -> Result<()>;
    /// The effective update channel for the running version, as its wire
    /// name (a preferred channel wins, else the prerelease infers).
    fn effective_update_channel(&self, version: &str) -> String;
    /// The `/telemetry status` report: on or off and why, the endpoint,
    /// and the installation id.
    fn telemetry_status(&self) -> String;
    /// Persists `telemetry.enabled` (the TS key) and returns the report
    /// after the write (it names an environment variable or project
    /// setting that still decides).
    ///
    /// # Errors
    ///
    /// Returns `Err` when opening or persisting the settings
    /// store fails.
    fn set_telemetry_enabled(&self, enabled: bool) -> Result<String>;
    /// Whether the first-run telemetry disclosure is due in this
    /// interactive view (TS agent-session-services: telemetry enabled,
    /// onboarding already shown, notice not yet shown). Defaults to
    /// false: a client without the disclosure surface never shows it.
    #[must_use]
    fn telemetry_notice_due(&self) -> bool {
        false
    }
    /// Persist the notice-shown marker once the disclosure renders
    /// (TS `setTelemetryNoticeShown`).
    ///
    /// # Errors
    ///
    /// Returns `Err` when opening or persisting the settings
    /// store fails.
    fn set_telemetry_notice_shown(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct ThemeStubSettings {
    theme: Option<String>,
    context: crate::theme::ThemeLoadContext,
    /// When set, `theme_context()` blocks until the gate is released — the
    /// hanging-resolver tests' stand-in for a wedged `npm root -g` behind the
    /// startup `PackageManager::resolve`.
    gate: Option<std::sync::Arc<ThemeContextGate>>,
    fail_set_theme: bool,
    /// Every detail-setting write, as `key=value` in order.
    pub(crate) detail_writes: std::sync::Mutex<Vec<String>>,
}

/// A release valve for [`ThemeStubSettings::theme_context`]: the resolver
/// marks itself entered, then parks until the test releases it.
#[cfg(test)]
pub(crate) struct ThemeContextGate {
    entered: std::sync::Mutex<u32>,
    entered_signal: std::sync::Condvar,
    released: std::sync::Mutex<bool>,
    release_signal: std::sync::Condvar,
}

#[cfg(test)]
impl ThemeContextGate {
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            entered: std::sync::Mutex::new(0),
            entered_signal: std::sync::Condvar::new(),
            released: std::sync::Mutex::new(false),
            release_signal: std::sync::Condvar::new(),
        })
    }

    /// Block until a resolver has entered [`ThemeStubSettings::theme_context`],
    /// or `timeout` elapses (a self-bound so a resolver that never starts
    /// cannot wedge the runtime shutdown).
    pub(crate) fn wait_until_entered_within(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut entered = self.entered.lock().expect("gate lock");
        while *entered == 0 {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .entered_signal
                .wait_timeout(entered, deadline - now)
                .expect("gate lock");
            entered = guard;
        }
        true
    }

    /// Let the parked resolver through.
    pub(crate) fn release(&self) {
        *self.released.lock().expect("gate lock") = true;
        self.release_signal.notify_all();
    }

    fn enter_and_wait_for_release(&self) {
        *self.entered.lock().expect("gate lock") += 1;
        self.entered_signal.notify_all();
        let mut released = self.released.lock().expect("gate lock");
        while !*released {
            released = self.release_signal.wait(released).expect("gate lock");
        }
    }
}

#[cfg(test)]
impl ThemeStubSettings {
    pub(crate) fn new(theme: Option<&str>, context: crate::theme::ThemeLoadContext) -> Self {
        Self {
            theme: theme.map(str::to_string),
            context,
            gate: None,
            fail_set_theme: false,
            detail_writes: std::sync::Mutex::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn with_failing_set_theme(mut self) -> Self {
        self.fail_set_theme = true;
        self
    }

    /// [`Self::new`] with a [`ThemeContextGate`] parking `theme_context()`.
    pub(crate) fn gated(
        theme: Option<&str>,
        context: crate::theme::ThemeLoadContext,
        gate: std::sync::Arc<ThemeContextGate>,
    ) -> Self {
        Self {
            gate: Some(gate),
            ..Self::new(theme, context)
        }
    }
}

#[cfg(test)]
impl ClientSettings for ThemeStubSettings {
    fn compaction_threshold_percent(&self) -> f64 {
        80.0
    }
    fn set_compaction_threshold_percent(&self, _percent: f64) -> Result<()> {
        Ok(())
    }
    fn theme(&self) -> Option<String> {
        self.theme.clone()
    }
    fn theme_context(&self) -> crate::theme::ThemeLoadContext {
        if let Some(gate) = &self.gate {
            gate.enter_and_wait_for_release();
        }
        self.context.clone()
    }
    fn set_theme(&self, _theme: &str) -> Result<()> {
        if self.fail_set_theme {
            anyhow::bail!("read-only settings");
        }
        Ok(())
    }
    fn show_images(&self) -> bool {
        true
    }
    fn set_show_images(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn clear_on_shrink(&self) -> bool {
        false
    }
    fn set_clear_on_shrink(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_terminal_progress(&self) -> bool {
        false
    }
    fn set_show_terminal_progress(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn image_auto_resize(&self) -> bool {
        true
    }
    fn set_image_auto_resize(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn block_images(&self) -> bool {
        false
    }
    fn set_block_images(&self, _blocked: bool) -> Result<()> {
        Ok(())
    }
    fn image_model(&self) -> Option<String> {
        None
    }
    fn enable_skill_commands(&self) -> bool {
        true
    }
    fn set_enable_skill_commands(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn enable_builtin_skills(&self) -> bool {
        true
    }
    fn set_enable_builtin_skills(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn show_hardware_cursor(&self) -> bool {
        false
    }
    fn set_show_hardware_cursor(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn editor_padding_x(&self) -> u64 {
        0
    }
    fn set_editor_padding_x(&self, _padding: u64) -> Result<()> {
        Ok(())
    }
    fn autocomplete_max_visible(&self) -> u64 {
        5
    }
    fn set_autocomplete_max_visible(&self, _max_visible: u64) -> Result<()> {
        Ok(())
    }
    fn quiet_startup(&self) -> bool {
        false
    }
    fn set_quiet_startup(&self, _quiet: bool) -> Result<()> {
        Ok(())
    }
    fn idle_eviction_minutes(&self) -> String {
        "90".to_string()
    }
    fn set_idle_eviction_minutes(&self, _value: &str) -> Result<()> {
        Ok(())
    }
    fn mermaid_rendering_mode(&self) -> String {
        "streaming".to_string()
    }
    fn set_mermaid_rendering_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn tree_filter_mode(&self) -> String {
        "user-only".to_string()
    }
    fn set_tree_filter_mode(&self, _mode: &str) -> Result<()> {
        Ok(())
    }
    fn default_service_tier(&self) -> String {
        "default".to_string()
    }
    fn set_default_service_tier(&self, _tier: &str) -> Result<()> {
        Ok(())
    }
    fn factory_enabled(&self) -> bool {
        false
    }
    fn set_factory_enabled(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn bots_enabled(&self) -> bool {
        false
    }
    fn set_bots_enabled(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn chat_detail(&self) -> String {
        "overview".to_string()
    }
    fn set_chat_detail(&self, detail: &str) -> Result<()> {
        self.detail_writes
            .lock()
            .expect("writes lock")
            .push(format!("chatDetail={detail}"));
        Ok(())
    }
    fn agents_view_detail(&self) -> String {
        self.detail_writes
            .lock()
            .expect("writes lock")
            .iter()
            .rev()
            .find_map(|write| write.strip_prefix("agentsViewDetail="))
            .unwrap_or("concise")
            .to_string()
    }
    fn set_agents_view_detail(&self, mode: &str) -> Result<()> {
        self.detail_writes
            .lock()
            .expect("writes lock")
            .push(format!("agentsViewDetail={mode}"));
        Ok(())
    }
    fn warnings_anthropic_extra_usage(&self) -> bool {
        true
    }
    fn set_warnings_anthropic_extra_usage(&self, _enabled: bool) -> Result<()> {
        Ok(())
    }
    fn update_channel(&self) -> Option<String> {
        None
    }
    fn set_update_channel(&self, _channel: &str) -> Result<()> {
        Ok(())
    }
    fn effective_update_channel(&self, _version: &str) -> String {
        "stable".to_string()
    }
    fn telemetry_status(&self) -> String {
        "off".to_string()
    }
    fn set_telemetry_enabled(&self, _enabled: bool) -> Result<String> {
        Ok("off".to_string())
    }
}
