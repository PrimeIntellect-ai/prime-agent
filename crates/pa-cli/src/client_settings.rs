//! The interactive client-settings seam implementation over the file-backed
//! settings manager for the run's directories.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pa_core::settings::SettingsManager;

use pa_tui::client_settings::ClientSettings;

/// The seam handle the interactive run carries.
#[derive(Clone)]
pub struct CliClientSettings {
    cwd: PathBuf,
    agent_dir: PathBuf,
    cli_theme_paths: Vec<PathBuf>,
    no_themes: bool,
    /// The parsed settings, read once and shared by every clone: `/settings`
    /// reads a couple dozen getters back to back. Setters write through it
    /// and `/reload` replaces it with a fresh read.
    manager: Arc<Mutex<Option<SettingsManager>>>,
    theme_context_cache: Arc<std::sync::Mutex<Option<pa_tui::theme::ThemeLoadContext>>>,
    theme_context_generation: Arc<std::sync::atomic::AtomicU64>,
}

impl CliClientSettings {
    #[cfg(test)]
    pub fn new(cwd: PathBuf, agent_dir: PathBuf) -> Arc<Self> {
        Self::new_with_themes(cwd, agent_dir, Vec::new(), /*no_themes*/ false)
    }

    pub fn new_with_themes(
        cwd: PathBuf,
        agent_dir: PathBuf,
        cli_theme_paths: Vec<PathBuf>,
        no_themes: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            cwd,
            agent_dir,
            cli_theme_paths,
            no_themes,
            manager: Arc::new(Mutex::new(None)),
            theme_context_cache: Arc::new(std::sync::Mutex::new(None)),
            theme_context_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// A fresh read of the settings files, bypassing the shared copy.
    fn read_manager(&self) -> SettingsManager {
        SettingsManager::create(&self.cwd, &self.agent_dir)
    }

    fn with_manager<R>(&self, f: impl FnOnce(&mut SettingsManager) -> R) -> R {
        let mut cached = self.manager.lock().unwrap_or_else(PoisonError::into_inner);
        f(cached.get_or_insert_with(|| self.read_manager()))
    }

    /// A setter through the shared copy. A failed write may leave the rejected value in the
    /// copy, so the copy drops and the next read starts from the files.
    fn write_setting<R>(&self, f: impl FnOnce(&mut SettingsManager) -> Result<R>) -> Result<R> {
        let mut cached = self.manager.lock().unwrap_or_else(PoisonError::into_inner);
        let written = f(cached.get_or_insert_with(|| self.read_manager()));
        if written.is_err() {
            *cached = None;
        }
        written
    }

    fn resolve_theme_context(&self) -> pa_tui::theme::ThemeLoadContext {
        let mut paths = self.cli_theme_paths.clone();
        if !self.no_themes {
            let mut manager = pa_core::packages::PackageManager::new(
                self.cwd.clone(),
                self.agent_dir.clone(),
                self.read_manager(),
            );
            if let Ok(resolved) = manager.resolve_with_on_missing(Some(&mut |_| {
                pa_core::packages::MissingSourceAction::Skip
            })) {
                paths.extend(
                    resolved
                        .themes
                        .into_iter()
                        .filter(pa_core::packages::ResolvedResource::enabled)
                        .map(|resource| resource.path),
                );
            }
        }
        pa_tui::theme::ThemeLoadContext::from_paths(paths)
    }
}

macro_rules! setting {
    ($get:ident, $set:ident, $getter:ident, $setter:ident, $ty:ty) => {
        fn $get(&self) -> $ty {
            self.with_manager(|manager| manager.$getter())
        }

        fn $set(&self, value: $ty) -> Result<()> {
            self.write_setting(|manager| manager.$setter(value))
        }
    };
}

macro_rules! str_setting {
    ($get:ident, $set:ident, $getter:ident, $setter:ident) => {
        fn $get(&self) -> String {
            self.with_manager(|manager| manager.$getter().to_string())
        }

        fn $set(&self, value: &str) -> Result<()> {
            self.write_setting(|manager| manager.$setter(value))
        }
    };
}

impl ClientSettings for CliClientSettings {
    fn reload_settings(&self) {
        let fresh = self.read_manager();
        *self.manager.lock().unwrap_or_else(PoisonError::into_inner) = Some(fresh);
    }

    fn harness_refinements(&self) -> bool {
        self.with_manager(|manager| manager.get_harness_refinements())
    }

    fn set_harness_refinements(&self, enabled: bool) -> Result<()> {
        self.write_setting(|manager| manager.set_harness_refinements(enabled))?;
        // Adoption bookkeeping stays off the UI input/paint path.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let settings = self.clone();
            runtime.spawn_blocking(move || {
                let manager = settings.read_manager();
                let client =
                    pa_core::session_engine::telemetry::build_client(&manager, &settings.agent_dir);
                let mut properties = pa_telemetry::Properties::new();
                properties.set("enabled", serde_json::json!(enabled));
                client.track("harness refinements changed", properties);
            });
        }
        Ok(())
    }

    fn compaction_threshold_percent(&self) -> f64 {
        self.with_manager(|manager| manager.get_compaction_threshold_percent())
    }

    fn set_compaction_threshold_percent(&self, percent: f64) -> Result<()> {
        self.write_setting(|manager| manager.set_compaction_threshold_percent(percent))?;
        let settings = self.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let manager = settings.read_manager();
                if crate::mode::telemetry_disabled(&manager) {
                    return;
                }
                let client =
                    pa_core::session_engine::telemetry::build_client(&manager, &settings.agent_dir);
                let mut properties = pa_telemetry::base_properties("interactive");
                properties.set("threshold_percent", serde_json::json!(percent));
                client.track("autocompact threshold changed", properties);
                let _ = client.shutdown().await;
            });
        }
        Ok(())
    }

    fn web_search_provider(&self) -> String {
        self.with_manager(|manager| manager.get_web_search_provider().id().to_string())
    }

    fn set_web_search_provider(&self, provider: &str) -> Result<()> {
        let parsed: pa_core::settings::WebSearchProvider = serde_json::from_value(
            serde_json::Value::String(provider.to_string()),
        )
        .map_err(|error| anyhow::anyhow!("Invalid web search provider \"{provider}\": {error}"))?;
        self.write_setting(|manager| manager.set_web_search_provider(parsed))?;
        let settings = self.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let manager = settings.read_manager();
                if crate::mode::telemetry_disabled(&manager) {
                    return;
                }
                let client =
                    pa_core::session_engine::telemetry::build_client(&manager, &settings.agent_dir);
                let mut properties = pa_telemetry::base_properties("interactive");
                properties.set("provider", serde_json::json!(parsed.id()));
                client.track("web search provider changed", properties);
                let _ = client.shutdown().await;
            });
        }
        Ok(())
    }

    fn theme(&self) -> Option<String> {
        self.with_manager(|manager| manager.get_theme().map(str::to_string))
    }

    fn cached_theme_context(&self) -> Option<pa_tui::theme::ThemeLoadContext> {
        self.theme_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn theme_context(&self) -> pa_tui::theme::ThemeLoadContext {
        if let Some(cached) = self.cached_theme_context() {
            return cached;
        }
        let observed = self
            .theme_context_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let resolved = self.resolve_theme_context();
        let mut cache = self
            .theme_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only populate on a cold cache if no `/reload` advanced the generation
        // while this startup warm was resolving.
        if cache.is_none()
            && self
                .theme_context_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                == observed
        {
            *cache = Some(resolved.clone());
        }
        cache.clone().unwrap_or(resolved)
    }

    fn refresh_theme_context(&self) -> pa_tui::theme::ThemeLoadContext {
        let generation = self
            .theme_context_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let resolved = self.resolve_theme_context();
        let mut cache = self
            .theme_context_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .theme_context_generation
            .load(std::sync::atomic::Ordering::SeqCst)
            == generation
        {
            *cache = Some(resolved.clone());
            return resolved;
        }
        cache.clone().unwrap_or(resolved)
    }

    fn set_theme(&self, theme: &str) -> Result<()> {
        self.write_setting(|manager| manager.set_theme(theme.to_string()))
    }

    fn default_service_tier(&self) -> String {
        // The wire name of the persisted default tier; "default" when
        // unset or unreadable. A fresh read: the daemon also persists this
        // key when `/tier` or `/fast` switches the session's tier.
        serde_json::to_value(self.read_manager().get_default_service_tier())
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "default".to_string())
    }

    fn set_default_service_tier(&self, tier: &str) -> Result<()> {
        let parsed: pa_types::ai::ServiceTier =
            serde_json::from_value(serde_json::Value::String(tier.to_string()))
                .map_err(|error| anyhow::anyhow!("Invalid service tier \"{tier}\": {error}"))?;
        self.write_setting(|manager| manager.set_default_service_tier(parsed))
    }

    setting!(
        show_images,
        set_show_images,
        get_show_images,
        set_show_images,
        bool
    );
    setting!(
        clear_on_shrink,
        set_clear_on_shrink,
        get_clear_on_shrink,
        set_clear_on_shrink,
        bool
    );
    setting!(
        show_terminal_progress,
        set_show_terminal_progress,
        get_show_terminal_progress,
        set_show_terminal_progress,
        bool
    );
    setting!(
        image_auto_resize,
        set_image_auto_resize,
        get_image_auto_resize,
        set_image_auto_resize,
        bool
    );
    setting!(
        block_images,
        set_block_images,
        get_block_images,
        set_block_images,
        bool
    );

    fn image_model(&self) -> Option<String> {
        self.with_manager(|manager| manager.get_image_model())
    }
    setting!(
        enable_skill_commands,
        set_enable_skill_commands,
        get_enable_skill_commands,
        set_enable_skill_commands,
        bool
    );
    setting!(
        enable_builtin_skills,
        set_enable_builtin_skills,
        get_enable_builtin_skills,
        set_enable_builtin_skills,
        bool
    );
    setting!(
        show_hardware_cursor,
        set_show_hardware_cursor,
        get_show_hardware_cursor,
        set_show_hardware_cursor,
        bool
    );
    setting!(
        emoji_shortcodes,
        set_emoji_shortcodes,
        get_emoji_shortcodes,
        set_emoji_shortcodes,
        bool
    );
    setting!(
        editor_padding_x,
        set_editor_padding_x,
        get_editor_padding_x,
        set_editor_padding_x,
        u64
    );
    setting!(
        autocomplete_max_visible,
        set_autocomplete_max_visible,
        get_autocomplete_max_visible,
        set_autocomplete_max_visible,
        u64
    );
    setting!(
        quiet_startup,
        set_quiet_startup,
        get_quiet_startup,
        set_quiet_startup,
        bool
    );
    str_setting!(
        idle_eviction_minutes,
        set_idle_eviction_minutes,
        get_idle_eviction_minutes,
        set_idle_eviction_minutes
    );
    str_setting!(
        mermaid_rendering_mode,
        set_mermaid_rendering_mode,
        get_mermaid_rendering_mode,
        set_mermaid_rendering_mode
    );
    str_setting!(
        tree_filter_mode,
        set_tree_filter_mode,
        get_tree_filter_mode,
        set_tree_filter_mode
    );
    str_setting!(
        chat_detail,
        set_chat_detail,
        get_chat_detail,
        set_chat_detail
    );
    str_setting!(
        agents_view_detail,
        set_agents_view_detail,
        get_agents_view_detail,
        set_agents_view_detail
    );
    setting!(
        factory_enabled,
        set_factory_enabled,
        get_factory_enabled,
        set_factory_enabled,
        bool
    );
    setting!(
        warnings_anthropic_extra_usage,
        set_warnings_anthropic_extra_usage,
        get_warnings_anthropic_extra_usage,
        set_warnings_anthropic_extra_usage,
        bool
    );

    /// `bots.enabled`: the hosted-sandbox spawn opt-in (unset reads
    /// as disabled).
    fn bots_enabled(&self) -> bool {
        self.with_manager(|manager| manager.get_bots_enabled())
    }

    /// `/bots on|off`: persists the gate, then reports the change on
    /// the background settings-event path (the same asynchronous
    /// delivery `set_compaction_threshold_percent` uses — never
    /// awaited on the input or paint path).
    fn set_bots_enabled(&self, enabled: bool) -> Result<()> {
        self.write_setting(|manager| manager.set_bots_enabled(enabled))?;
        let settings = self.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let manager = settings.read_manager();
                if crate::mode::telemetry_disabled(&manager) {
                    return;
                }
                let client =
                    pa_core::session_engine::telemetry::build_client(&manager, &settings.agent_dir);
                let mut properties = pa_telemetry::base_properties("interactive");
                properties.set("enabled", serde_json::json!(enabled));
                client.track("bots enabled changed", properties);
                let _ = client.shutdown().await;
            });
        }
        Ok(())
    }

    /// `updateChannel`: the settings enum's wire value; unset reads as
    /// `None`.
    fn update_channel(&self) -> Option<String> {
        let channel = self.with_manager(|manager| manager.get_update_channel())?;
        Some(
            match channel {
                pa_core::settings::UpdateChannel::Stable => "stable",
                pa_core::settings::UpdateChannel::Nightly => "nightly",
            }
            .to_string(),
        )
    }

    fn set_update_channel(&self, channel: &str) -> Result<()> {
        let channel = match channel {
            "stable" => pa_core::settings::UpdateChannel::Stable,
            "nightly" => pa_core::settings::UpdateChannel::Nightly,
            _ => anyhow::bail!("unknown update channel: {channel}"),
        };
        self.write_setting(|manager| manager.set_update_channel(channel))
    }

    fn effective_update_channel(&self, version: &str) -> String {
        let preferred = self
            .with_manager(|manager| manager.get_update_channel())
            .map(|channel| match channel {
                pa_core::settings::UpdateChannel::Stable => {
                    pa_core::update::version::UpdateChannel::Stable
                }
                pa_core::settings::UpdateChannel::Nightly => {
                    pa_core::update::version::UpdateChannel::Nightly
                }
            });
        pa_core::update::version::resolve_update_channel(version, preferred)
            .wire_name()
            .to_string()
    }

    fn telemetry_status(&self) -> String {
        self.with_manager(|manager| {
            pa_core::session_engine::telemetry::telemetry_status_text(manager, &self.agent_dir)
        })
    }

    fn set_telemetry_enabled(&self, enabled: bool) -> Result<String> {
        self.write_setting(|manager| {
            pa_core::session_engine::telemetry::set_telemetry_enabled_text(
                manager,
                &self.agent_dir,
                enabled,
            )
        })
    }

    fn telemetry_notice_due(&self) -> bool {
        // TS agent-session-services: telemetry enabled, onboarding
        // already shown (a first interactive launch belongs to the
        // onboarding screen; the notice surfaces on the next launch),
        // and the notice not yet shown.
        self.with_manager(|manager| {
            pa_core::session_engine::telemetry::telemetry_switch(manager).enabled()
                && manager.get_onboarding_shown()
                && !manager.get_telemetry_notice_shown()
        })
    }

    fn set_telemetry_notice_shown(&self) -> Result<()> {
        self.write_setting(|manager| manager.set_telemetry_notice_shown(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seam over the real pa-core settings store.
    #[test]
    fn seam_round_trips_through_the_settings_store() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let settings = CliClientSettings::new(dir.path().to_path_buf(), agent_dir.clone());

        assert!(settings.show_images());
        assert!(!settings.quiet_startup());
        assert_eq!(settings.idle_eviction_minutes(), "90");
        assert_eq!(settings.mermaid_rendering_mode(), "streaming");
        assert_eq!(settings.tree_filter_mode(), "user-only");
        assert!(settings.warnings_anthropic_extra_usage());

        settings.set_theme("dark").expect("theme");
        settings.set_idle_eviction_minutes("off").expect("idle");
        settings.set_tree_filter_mode("all").expect("tree filter");
        settings.set_show_images(false).expect("show images");

        assert_eq!(settings.theme().as_deref(), Some("dark"));
        assert_eq!(settings.idle_eviction_minutes(), "off");
        assert_eq!(settings.tree_filter_mode(), "all");
        assert!(!settings.show_images());

        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["theme"], "dark");
        assert_eq!(value["idleEvictionMinutes"], "off");
        assert_eq!(value["treeFilterMode"], "all");

        // The web search provider defaults to Serper and persists the choice.
        assert_eq!(settings.web_search_provider(), "serper");
        settings.set_web_search_provider("eco").expect("provider");
        assert_eq!(settings.web_search_provider(), "eco");
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["webSearchProvider"], "eco");

        // The update channel starts unset (the version infers it) and
        // pins through the /nightly off path's seam.
        assert_eq!(settings.update_channel(), None);
        settings.set_update_channel("stable").expect("channel");
        assert_eq!(settings.update_channel().as_deref(), Some("stable"));
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["updateChannel"], "stable");
        // ...and the /nightly on path's.
        settings.set_update_channel("nightly").expect("channel");
        assert_eq!(settings.update_channel().as_deref(), Some("nightly"));

        // The factory's opt-in gate (`/factory on|off|status`): unset reads
        // as disabled (the default off), and the write persists the exact
        // nested-camelCase key the kernel's gate and the daemon's lane
        // advertisement read -- over the same document, leaving the other
        // keys alone.
        assert!(!settings.factory_enabled());
        settings.set_factory_enabled(true).expect("factory enabled");
        assert!(settings.factory_enabled());
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["factory"]["enabled"], true);
        assert_eq!(value["theme"], "dark", "the write leaves the other keys");
        settings
            .set_factory_enabled(false)
            .expect("factory disabled");
        assert!(!settings.factory_enabled());
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["factory"]["enabled"], false);

        // The bots opt-in gate (`/bots on|off|status`): the same
        // contract over its own nested-camelCase key -- the exact key
        // the daemon's sandbox-admission gate reads, with the factory
        // key left alone.
        assert!(!settings.bots_enabled());
        settings.set_bots_enabled(true).expect("bots enabled");
        assert!(settings.bots_enabled());
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["bots"]["enabled"], true);
        assert_eq!(
            value["factory"]["enabled"], false,
            "the factory key is untouched"
        );
        settings.set_bots_enabled(false).expect("bots disabled");
        assert!(!settings.bots_enabled());
        let content =
            std::fs::read_to_string(agent_dir.join("settings.json")).expect("settings file");
        let value: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(value["bots"]["enabled"], false);
    }

    /// Getters read the parsed settings once: an edit behind the cache stays
    /// invisible until `/reload`, while setters write through it.
    #[test]
    fn getters_share_one_read_until_reload_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let path = agent_dir.join("settings.json");
        std::fs::write(&path, r#"{"theme":"dark"}"#).expect("settings");
        let settings = CliClientSettings::new(dir.path().to_path_buf(), agent_dir);
        assert_eq!(settings.theme().as_deref(), Some("dark"));

        std::fs::write(&path, r#"{"theme":"light","quietStartup":true}"#).expect("edit");
        assert_eq!(settings.theme().as_deref(), Some("dark"));
        assert!(!settings.quiet_startup());

        settings.reload_settings();
        assert_eq!(settings.theme().as_deref(), Some("light"));
        assert!(settings.quiet_startup());

        settings.set_theme("prime").expect("theme");
        assert_eq!(settings.theme().as_deref(), Some("prime"));
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(value["theme"], "prime");
        assert_eq!(value["quietStartup"], true);
    }

    /// The daemon persists `defaultServiceTier` on a `/tier` or `/fast`
    /// switch, so the getter sees that write without a `/reload`.
    #[test]
    fn default_service_tier_sees_writes_behind_the_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let settings = CliClientSettings::new(dir.path().to_path_buf(), agent_dir.clone());
        assert_eq!(settings.default_service_tier(), "default");
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultServiceTier":"priority"}"#,
        )
        .expect("daemon write");
        assert_eq!(settings.default_service_tier(), "priority");
    }

    #[test]
    fn theme_context_excludes_themes_disabled_via_settings_override() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        let themes_dir = agent_dir.join("themes");
        std::fs::create_dir_all(&themes_dir).expect("themes dir");
        std::fs::write(
            themes_dir.join("custom.json"),
            r##"{"name":"custom","colors":{"accent":"#112233"}}"##,
        )
        .expect("custom theme");
        std::fs::write(
            themes_dir.join("kept.json"),
            r##"{"name":"kept","colors":{"accent":"#445566"}}"##,
        )
        .expect("kept theme");
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"themes":["-themes/custom.json"]}"#,
        )
        .expect("settings");

        let settings = CliClientSettings::new(dir.path().to_path_buf(), agent_dir);
        let ctx = settings.theme_context();
        let names = pa_tui::theme::available_theme_names(&ctx);
        assert!(names.contains(&"kept".to_string()));
        assert!(!names.contains(&"custom".to_string()));
    }

    #[test]
    fn theme_context_includes_package_themes_and_honors_no_themes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        let cwd = dir.path().join("project");
        let pkg_dir = dir.path().join("theme-pkg");
        let cli_theme = dir.path().join("cli-only.json");
        std::fs::create_dir_all(pkg_dir.join("themes")).expect("pkg themes");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::create_dir_all(&cwd).expect("cwd");
        std::fs::write(
            pkg_dir.join("themes/pkg-theme.json"),
            r##"{"name":"pkg-theme","colors":{"accent":"#abcdef"}}"##,
        )
        .expect("pkg theme");
        std::fs::write(
            &cli_theme,
            r##"{"name":"cli-only","colors":{"accent":"#123456"}}"##,
        )
        .expect("cli theme");
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({ "packages": [pkg_dir.display().to_string()] }).to_string(),
        )
        .expect("settings");

        let settings = CliClientSettings::new_with_themes(
            cwd.clone(),
            agent_dir.clone(),
            vec![cli_theme.clone()],
            /*no_themes*/ false,
        );
        let names = pa_tui::theme::available_theme_names(&settings.theme_context());
        assert!(names.contains(&"pkg-theme".to_string()));
        assert!(names.contains(&"cli-only".to_string()));

        let no_themes = CliClientSettings::new_with_themes(
            cwd,
            agent_dir,
            vec![cli_theme],
            /*no_themes*/ true,
        );
        let restricted = pa_tui::theme::available_theme_names(&no_themes.theme_context());
        assert!(!restricted.contains(&"pkg-theme".to_string()));
        assert!(restricted.contains(&"cli-only".to_string()));
    }

    #[test]
    fn theme_context_caches_until_refresh_theme_context() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        let themes_dir = agent_dir.join("themes");
        std::fs::create_dir_all(&themes_dir).expect("themes dir");
        std::fs::write(
            themes_dir.join("first.json"),
            r##"{"name":"first","colors":{"accent":"#112233"}}"##,
        )
        .expect("first theme");

        let settings = CliClientSettings::new(dir.path().to_path_buf(), agent_dir);
        let first_names = pa_tui::theme::available_theme_names(&settings.theme_context());
        assert!(first_names.contains(&"first".to_string()));

        // Adding a theme on disk does not re-walk packages on cached reads.
        std::fs::write(
            themes_dir.join("second.json"),
            r##"{"name":"second","colors":{"accent":"#445566"}}"##,
        )
        .expect("second theme");
        let cached_names = pa_tui::theme::available_theme_names(&settings.theme_context());
        assert!(!cached_names.contains(&"second".to_string()));

        // Explicit refresh re-resolves and updates the cache.
        let refreshed_names =
            pa_tui::theme::available_theme_names(&settings.refresh_theme_context());
        assert!(refreshed_names.contains(&"second".to_string()));
        let after_names = pa_tui::theme::available_theme_names(&settings.theme_context());
        assert!(after_names.contains(&"second".to_string()));
    }

    #[test]
    fn cached_theme_context_is_none_until_warmed_and_never_resolves_synchronously() {
        let dir = tempfile::tempdir().unwrap();
        let settings = CliClientSettings::new(dir.path().to_path_buf(), dir.path().join("agent"));
        assert!(
            settings.cached_theme_context().is_none(),
            "cold cache must return None so UI callers never trigger synchronous package resolution"
        );
        let warmed = settings.theme_context();
        assert_eq!(settings.cached_theme_context(), Some(warmed));
    }

    #[test]
    fn refresh_theme_context_bumps_generation_preventing_stale_warm_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let settings = CliClientSettings::new(dir.path().to_path_buf(), dir.path().join("agent"));
        assert_eq!(
            settings
                .theme_context_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let refreshed = settings.refresh_theme_context();
        assert_eq!(
            settings
                .theme_context_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(settings.cached_theme_context(), Some(refreshed));
    }
}
