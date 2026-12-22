//! The interactive settings-menu accessors (TS settings-manager getters and setters behind the
//! `/settings` rows). Every setter writes the global scope like the TS `markModified` + `save`
//! pair; every getter reads the merged effective settings with the TS defaults.

use anyhow::{anyhow, Result};

use super::manager::SettingsManager;
use super::types::WebSearchProvider;

impl SettingsManager {
    /// Global preference controlling refinement creation and context loading (default on).
    /// Project settings cannot override the user's master switch.
    #[must_use]
    pub fn get_harness_refinements(&self) -> bool {
        self.global_settings().harness_refinements.unwrap_or(true)
    }

    /// Persist the master harness switch to the global settings scope.
    ///
    /// # Errors
    /// Returns an error when the global scope cannot be saved.
    pub fn set_harness_refinements(&mut self, enabled: bool) -> Result<()> {
        self.global_mut().harness_refinements = Some(enabled);
        self.save_global_scope(&["harnessRefinements"])
    }

    /// The service the bundled websearch skill queries (default Serper). Global only, like the
    /// stored keys it selects between: project settings cannot switch it.
    #[must_use]
    pub fn get_web_search_provider(&self) -> WebSearchProvider {
        self.global_settings()
            .web_search_provider
            .unwrap_or_default()
    }

    /// Persist the web search provider to the global settings scope.
    ///
    /// # Errors
    /// Returns an error when the global scope cannot be saved.
    pub fn set_web_search_provider(&mut self, provider: WebSearchProvider) -> Result<()> {
        self.global_mut().web_search_provider = Some(provider);
        self.save_global_scope(&["webSearchProvider"])
    }

    /// The percentage ceiling for automatic compaction (default 95%).
    #[must_use]
    pub fn get_compaction_threshold_percent(&self) -> f64 {
        self.settings()
            .compaction
            .as_ref()
            .and_then(|settings| settings.threshold_percent)
            .filter(|percent| pa_types::compaction::is_valid_threshold_percent(*percent))
            .unwrap_or(crate::session_engine::compaction::DEFAULT_THRESHOLD_PERCENT)
    }

    /// Persist the requested percentage without changing reserve or summary budgets.
    ///
    /// # Errors
    /// Returns an error for values outside 1–100%, non-finite values, or a failed save.
    pub fn set_compaction_threshold_percent(&mut self, percent: f64) -> Result<()> {
        if !pa_types::compaction::is_valid_threshold_percent(percent) {
            return Err(anyhow!(
                "Auto-compact threshold must be a number from 1 to 100 percent"
            ));
        }
        self.global_mut()
            .compaction
            .get_or_insert_with(Default::default)
            .threshold_percent = Some(percent);
        self.save_global_scope(&["compaction.thresholdPercent"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_show_images(&mut self, show: bool) -> Result<()> {
        self.global_mut()
            .terminal
            .get_or_insert_with(Default::default)
            .show_images = Some(show);
        self.save_global_scope(&["terminal.showImages"])
    }

    /// `terminal.clearOnShrink` (TS default: the `PI_CLEAR_ON_SHRINK`
    /// environment value; this port has no such override).
    #[must_use]
    pub fn get_clear_on_shrink(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.clear_on_shrink)
            .unwrap_or(false)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_clear_on_shrink(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .terminal
            .get_or_insert_with(Default::default)
            .clear_on_shrink = Some(enabled);
        self.save_global_scope(&["terminal.clearOnShrink"])
    }

    #[must_use]
    pub fn get_show_terminal_progress(&self) -> bool {
        self.settings()
            .terminal
            .as_ref()
            .and_then(|terminal| terminal.show_terminal_progress)
            .unwrap_or(false)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_show_terminal_progress(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .terminal
            .get_or_insert_with(Default::default)
            .show_terminal_progress = Some(enabled);
        self.save_global_scope(&["terminal.showTerminalProgress"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_fullscreen_mouse(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .terminal
            .get_or_insert_with(Default::default)
            .fullscreen_mouse = Some(enabled);
        self.save_global_scope(&["terminal.fullscreenMouse"])
    }

    #[must_use]
    pub fn get_image_auto_resize(&self) -> bool {
        self.settings()
            .images
            .as_ref()
            .and_then(|images| images.auto_resize)
            .unwrap_or(true)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_image_auto_resize(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .images
            .get_or_insert_with(Default::default)
            .auto_resize = Some(enabled);
        self.save_global_scope(&["images.autoResize"])
    }

    /// `images.blockImages` (default off): on in the global OR the project scope. A project can
    /// turn the privacy block on but never off, so a checked-out repo's settings file cannot
    /// unblock images the machine owner blocked.
    #[must_use]
    pub fn get_block_images(&self) -> bool {
        [self.global_settings(), self.project_settings()]
            .into_iter()
            .any(|scope| scope.images.as_ref().and_then(|images| images.block_images) == Some(true))
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_block_images(&mut self, blocked: bool) -> Result<()> {
        self.global_mut()
            .images
            .get_or_insert_with(Default::default)
            .block_images = Some(blocked);
        self.save_global_scope(&["images.blockImages"])
    }

    #[must_use]
    pub fn get_enable_skill_commands(&self) -> bool {
        self.settings().enable_skill_commands.unwrap_or(true)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_enable_skill_commands(&mut self, enabled: bool) -> Result<()> {
        self.global_mut().enable_skill_commands = Some(enabled);
        self.save_global_scope(&["enableSkillCommands"])
    }

    #[must_use]
    pub fn get_enable_builtin_skills(&self) -> bool {
        self.settings().enable_builtin_skills.unwrap_or(true)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_enable_builtin_skills(&mut self, enabled: bool) -> Result<()> {
        self.global_mut().enable_builtin_skills = Some(enabled);
        self.save_global_scope(&["enableBuiltinSkills"])
    }

    /// `showHardwareCursor` (TS default false; the `PI_HARDWARE_CURSOR`
    /// override is not part of this port).
    #[must_use]
    pub fn get_show_hardware_cursor(&self) -> bool {
        self.settings().show_hardware_cursor.unwrap_or(false)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_show_hardware_cursor(&mut self, enabled: bool) -> Result<()> {
        self.global_mut().show_hardware_cursor = Some(enabled);
        self.save_global_scope(&["showHardwareCursor"])
    }

    /// `emojiShortcodes` (default true).
    #[must_use]
    pub fn get_emoji_shortcodes(&self) -> bool {
        self.settings().emoji_shortcodes.unwrap_or(true)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_emoji_shortcodes(&mut self, enabled: bool) -> Result<()> {
        self.global_mut().emoji_shortcodes = Some(enabled);
        self.save_global_scope(&["emojiShortcodes"])
    }

    #[must_use]
    pub fn get_editor_padding_x(&self) -> u64 {
        self.settings().editor_padding_x.unwrap_or(0)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_editor_padding_x(&mut self, padding: u64) -> Result<()> {
        self.global_mut().editor_padding_x = Some(padding.min(3));
        self.save_global_scope(&["editorPaddingX"])
    }

    #[must_use]
    pub fn get_autocomplete_max_visible(&self) -> u64 {
        self.settings().autocomplete_max_visible.unwrap_or(5)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_autocomplete_max_visible(&mut self, max_visible: u64) -> Result<()> {
        self.global_mut().autocomplete_max_visible = Some(max_visible.clamp(3, 20));
        self.save_global_scope(&["autocompleteMaxVisible"])
    }

    #[must_use]
    pub fn get_quiet_startup(&self) -> bool {
        self.settings().quiet_startup.unwrap_or(false)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_quiet_startup(&mut self, quiet: bool) -> Result<()> {
        self.global_mut().quiet_startup = Some(quiet);
        self.save_global_scope(&["quietStartup"])
    }

    /// `idleEvictionMinutes` (TS `number | "off"`; a `none` value or an
    /// invalid number falls back to the default like the TS getter).
    #[must_use]
    pub fn get_idle_eviction_minutes(&self) -> String {
        match self.settings().idle_eviction_minutes.as_ref() {
            Some(value) if value.as_str() == Some("off") || value.as_str() == Some("none") => {
                "off".to_string()
            }
            Some(value) => match value.as_f64() {
                Some(number) if number.is_finite() && number > 0.0 => {
                    let rounded = number.round();
                    if (number - rounded).abs() < f64::EPSILON {
                        format!("{rounded:.0}")
                    } else {
                        format!("{number}")
                    }
                }
                _ => super::manager::DEFAULT_IDLE_EVICTION_MINUTES.to_string(),
            },
            None => super::manager::DEFAULT_IDLE_EVICTION_MINUTES.to_string(),
        }
    }

    /// # Errors
    ///
    /// Returns an error when the value is neither `"off"` nor a positive
    /// finite number, or when the global settings scope cannot be saved.
    pub fn set_idle_eviction_minutes(&mut self, value: &str) -> Result<()> {
        if value == "off" {
            self.global_mut().idle_eviction_minutes = Some(serde_json::json!("off"));
            return self.save_global_scope(&["idleEvictionMinutes"]);
        }
        let number: f64 = value
            .parse()
            .map_err(|_| anyhow!("Idle eviction minutes must be a positive number or off"))?;
        if !number.is_finite() || number <= 0.0 {
            return Err(anyhow!(
                "Idle eviction minutes must be a positive number or off"
            ));
        }
        self.global_mut().idle_eviction_minutes = Some(serde_json::json!(number));
        self.save_global_scope(&["idleEvictionMinutes"])
    }

    /// `markdown.mermaid` (TS default `streaming`; only `off` and `final` are recognized).
    #[must_use]
    pub fn get_mermaid_rendering_mode(&self) -> &'static str {
        match self
            .settings()
            .markdown
            .as_ref()
            .and_then(|markdown| markdown.mermaid)
        {
            Some(super::types::MermaidRenderingMode::Off) => "off",
            Some(super::types::MermaidRenderingMode::Final) => "final",
            _ => "streaming",
        }
    }

    /// `markdown.mermaid` setter (`off`, `final`, or `streaming`).
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown rendering mode, or when the global
    /// settings scope cannot be saved.
    pub fn set_mermaid_rendering_mode(&mut self, mode: &str) -> Result<()> {
        let parsed = match mode {
            "off" => super::types::MermaidRenderingMode::Off,
            "final" => super::types::MermaidRenderingMode::Final,
            "streaming" => super::types::MermaidRenderingMode::Streaming,
            other => return Err(anyhow!("Unknown mermaid rendering mode: {other}")),
        };
        self.global_mut()
            .markdown
            .get_or_insert_with(Default::default)
            .mermaid = Some(parsed);
        self.save_global_scope(&["markdown.mermaid"])
    }

    #[must_use]
    pub fn get_warnings_anthropic_extra_usage(&self) -> bool {
        self.settings()
            .warnings
            .as_ref()
            .and_then(|warnings| warnings.anthropic_extra_usage)
            .unwrap_or(true)
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_warnings_anthropic_extra_usage(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .warnings
            .get_or_insert_with(Default::default)
            .anthropic_extra_usage = Some(enabled);
        self.save_global_scope(&["warnings.anthropicExtraUsage"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_tree_filter_mode(&mut self, mode: &str) -> Result<()> {
        self.global_mut().tree_filter_mode = Some(mode.to_string());
        self.save_global_scope(&["treeFilterMode"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_chat_detail(&mut self, detail: &str) -> Result<()> {
        self.global_mut().chat_detail = Some(detail.to_string());
        self.save_global_scope(&["chatDetail"])
    }

    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_agents_view_detail(&mut self, mode: &str) -> Result<()> {
        self.global_mut().agents_view_detail = Some(mode.to_string());
        self.save_global_scope(&["agentsViewDetail"])
    }

    /// `factory.enabled` (the agent factory's opt-in gate): unset reads
    /// as disabled — the factory stays off until the user runs
    /// `/factory on`. The read is GLOBAL SCOPE ONLY, exactly the agent-dir
    /// document `set_factory_enabled` writes and the kernel's factory gate
    /// reads, so no project-scope override can flip the gate out from
    /// under the kernel (a project `.prime/agent/settings.json` with
    /// `factory.enabled` never diverges the daemon's lane advertisement
    /// or the client's `/factory status` from what the kernel will do).
    #[must_use]
    pub fn get_factory_enabled(&self) -> bool {
        self.global_settings()
            .factory
            .as_ref()
            .and_then(|factory| factory.enabled)
            .unwrap_or(false)
    }

    /// `factory.enabled` setter: persists the opt-in gate to the global
    /// scope (the same shared settings key the daemon's lane advertisement
    /// and the kernel's factory gate read).
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_factory_enabled(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .factory
            .get_or_insert_with(Default::default)
            .enabled = Some(enabled);
        self.save_global_scope(&["factory.enabled"])
    }

    /// `bots.enabled` (the hosted-sandbox spawn opt-in): a strict
    /// raw-global read — the document must carry `bots` as an object
    /// with an `enabled` boolean, so unset, malformed, and non-boolean
    /// shapes (an array like `{"bots":[true]}`) all read as the
    /// disabled default. The daemon's sandbox-admission gate and
    /// `/bots status` ride this one global read, so a project-scope
    /// document can never flip the gate under either of them.
    #[must_use]
    pub fn get_bots_enabled(&self) -> bool {
        self.global_raw().is_some_and(|document| {
            document
                .get("bots")
                .and_then(|bots| bots.get("enabled"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
    }

    /// `bots.github`: new bots get GitHub access unless the global
    /// settings set it to `false`.
    #[must_use]
    pub fn get_bots_github(&self) -> bool {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("github")?.as_bool())
            .unwrap_or(true)
    }

    /// `bots.maxBots` (default 10): the owner's bot list size cap, children
    /// included. Unset, malformed, and non-positive values read as the
    /// default.
    #[must_use]
    pub fn get_bots_max_bots(&self) -> u64 {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("maxBots")?.as_u64())
            .filter(|max| *max >= 1)
            .unwrap_or(crate::settings::types::DEFAULT_BOTS_MAX_BOTS as u64)
    }

    /// `bots.maxCpu` (default 16): the largest vCPU count a bot sandbox
    /// may request. Unset, malformed, and non-positive values read as
    /// the default.
    #[must_use]
    pub fn get_bots_max_cpu(&self) -> u32 {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("maxCpu")?.as_u64())
            .and_then(|max| u32::try_from(max).ok())
            .filter(|max| *max >= 1)
            .unwrap_or(crate::settings::types::DEFAULT_BOTS_MAX_CPU)
    }

    /// `bots.maxMemoryGb` (default 32): the largest memory in GB a bot
    /// sandbox may request. Unset, malformed, and non-positive values
    /// read as the default.
    #[must_use]
    pub fn get_bots_max_memory_gb(&self) -> u32 {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("maxMemoryGb")?.as_u64())
            .and_then(|max| u32::try_from(max).ok())
            .filter(|max| *max >= 1)
            .unwrap_or(crate::settings::types::DEFAULT_BOTS_MAX_MEMORY_GB)
    }

    /// `bots.gitIdentity`: the git author the bots commit as, when the
    /// global settings name both a name and an email.
    #[must_use]
    pub fn get_bots_git_identity(&self) -> Option<crate::settings::BotGitIdentity> {
        let identity = self.global_raw()?.get("bots")?.get("gitIdentity")?.clone();
        serde_json::from_value::<crate::settings::BotGitIdentity>(identity)
            .ok()
            .filter(|identity| !identity.name.is_empty() && !identity.email.is_empty())
    }

    /// `bots.inject.<name>`: whether bots get the credential `name` (an
    /// auth storage id). On unless the global settings set it to `false`.
    #[must_use]
    pub fn get_bots_inject(&self, name: &str) -> bool {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("inject")?.get(name)?.as_bool())
            .unwrap_or(true)
    }

    /// `bots.inject.<name>` setter, in the global scope.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_bots_inject(&mut self, name: &str, inject: bool) -> Result<()> {
        self.global_mut()
            .bots
            .get_or_insert_with(Default::default)
            .inject
            .get_or_insert_with(Default::default)
            .insert(name.to_string(), inject);
        self.save_global_scope(&["bots.inject"])?;
        if let Some(message) = self.global_load_error() {
            return Err(anyhow!(
                "bots.inject not saved: the global settings file could not be read: {message}"
            ));
        }
        Ok(())
    }

    /// `bots.secrets`: the custom bot secrets that parse.
    #[must_use]
    pub fn get_bots_secrets(
        &self,
    ) -> std::collections::BTreeMap<String, crate::settings::BotSecretDef> {
        self.global_raw()
            .and_then(|document| document.get("bots")?.get("secrets")?.as_object().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(name, def)| Some((name, serde_json::from_value(def).ok()?)))
            .collect()
    }

    /// Add, replace, or (with `None`) remove the custom bot secret `name`
    /// in `bots.secrets`, and drop its `bots.inject` entry on removal.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be saved.
    pub fn set_bots_secret(
        &mut self,
        name: &str,
        def: Option<&crate::settings::BotSecretDef>,
    ) -> Result<()> {
        let bots = self.global_mut().bots.get_or_insert_with(Default::default);
        let mut map = match bots.secrets.take() {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        let mut fields = vec!["bots.secrets"];
        if let Some(def) = def {
            map.insert(name.to_string(), serde_json::to_value(def)?);
        } else {
            map.remove(name);
            if bots
                .inject
                .as_mut()
                .is_some_and(|inject| inject.remove(name).is_some())
            {
                fields.push("bots.inject");
            }
        }
        bots.secrets = (!map.is_empty()).then_some(serde_json::Value::Object(map));
        self.save_global_scope(&fields)?;
        if let Some(message) = self.global_load_error() {
            return Err(anyhow!(
                "bots.secrets not saved: the global settings file could not be read: {message}"
            ));
        }
        Ok(())
    }

    /// `bots.selfPauseMinutes`: how long a bot's guest daemon stays idle
    /// before it asks the relay to pause its sandbox (see
    /// [`crate::settings::BotsSettings`]). Unset is the default; `0`
    /// disables the timer.
    #[must_use]
    pub fn get_bots_self_pause_minutes(&self) -> Option<u64> {
        self.global_raw()?
            .get("bots")?
            .get("selfPauseMinutes")?
            .as_u64()
    }

    /// `bots.relay.url`: the always-on relay that pauses a bot's sandbox
    /// on the guest's request; unset turns the guest-side self-pause off.
    /// The value is trimmed. `https` is required — the owner's daemon sends
    /// its relay token and every bot's pause token to this URL, so a plain
    /// `http` URL would send them in clear text — except for a loopback
    /// host (a local relay). Userinfo, a query, or a fragment is refused,
    /// and so is a URL without a host.
    #[must_use]
    pub fn get_bots_relay_url(&self) -> Option<String> {
        let url = self
            .global_raw()?
            .get("bots")?
            .get("relay")?
            .get("url")?
            .as_str()?
            .trim()
            .to_string();
        let parsed = url::Url::parse(&url).ok()?;
        let loopback = matches!(
            parsed.host(),
            Some(url::Host::Ipv4(address)) if address.is_loopback()
        ) || matches!(
            parsed.host(),
            Some(url::Host::Ipv6(address)) if address.is_loopback()
        ) || matches!(
            parsed.host(),
            Some(url::Host::Domain(host)) if host.eq_ignore_ascii_case("localhost")
        );
        let accepted = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
        let clean = parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && !parsed.host_str().unwrap_or_default().is_empty();
        (accepted && clean).then_some(url)
    }

    /// `bots.relay.token`: the relay-issued credential the daemon presents
    /// when it registers a bot's pause token with the relay.
    #[must_use]
    pub fn get_bots_relay_token(&self) -> Option<String> {
        let token = self
            .global_raw()?
            .get("bots")?
            .get("relay")?
            .get("token")?
            .as_str()?
            .trim()
            .to_string();
        (!token.is_empty()).then_some(token)
    }

    /// `bots.enabled` setter: persists the opt-in gate to the global
    /// scope (the same shared settings key the daemon's
    /// sandbox-admission gate reads).
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings scope cannot be
    /// saved, including the skipped save on a global file that could
    /// not be read: the manager never rewrites a scope it failed to
    /// load, so the setter reports that refusal instead of a write
    /// that never landed.
    pub fn set_bots_enabled(&mut self, enabled: bool) -> Result<()> {
        self.global_mut()
            .bots
            .get_or_insert_with(Default::default)
            .enabled = Some(enabled);
        self.save_global_scope(&["bots.enabled"])?;
        if let Some(message) = self.global_load_error() {
            return Err(anyhow!(
                "bots.enabled not saved: the global settings file could not be read: {message}"
            ));
        }
        Ok(())
    }
}
