//! The `/settings` menu and its row-apply/persist switches, the `/import`
//! confirm flow, and the fast/rlm-max-depth/reload command surface. The
//! fullscreen toggle is retired (the operator's 2026-09-28 ruling removed
//! the setting and the command).
use super::{
    key_event_to_id, AgentView, DaemonCommand, Duration, KeyEvent, Map, Overlay, PathBuf, Result,
    SessionUi, StatusKind, Value, UI_REQUEST_TIMEOUT_MS,
};

/// The `/reload` task's success payload: optional catalog refresh warning plus
/// the freshly resolved theme context computed off the UI thread.
pub(crate) struct ReloadOutcome {
    pub(crate) catalog_warning: Option<String>,
    pub(crate) theme_context: crate::theme::ThemeLoadContext,
}

/// The `/reload` task's report: the resolved reload outcome on success, or the
/// fatal reload failure message.
pub(crate) type ReloadNote = Result<ReloadOutcome, String>;

/// The question a pending confirm answers (callers await inline in TS;
/// the TUI loop parks the continuation instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingConfirm {
    /// `/import <path>`: replace the current session with the JSONL file.
    Import { path: String },
    /// The import's stored session cwd is gone: `Yes` retries with the
    /// fallback cwd.
    ImportCwdFallback { path: String, fallback_cwd: String },
    /// `/update`: `Yes` spawns the out-of-band installer run (the confirm
    /// guards the binary replacement, not the session).
    Update,
}

impl SessionUi {
    fn resolved_theme_context(&self) -> crate::theme::ThemeLoadContext {
        self.client_settings
            .as_ref()
            .and_then(|settings| settings.cached_theme_context())
            .unwrap_or_default()
    }

    /// The shipped CHANGELOG.md path: the package directory (`PI_PACKAGE_DIR`
    /// wins, else the running executable's directory) plus `CHANGELOG.md`.
    pub(super) fn changelog_path() -> std::path::PathBuf {
        let package_dir = match std::env::var("PI_PACKAGE_DIR") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(".")),
        };
        package_dir.join("CHANGELOG.md")
    }

    // Session import (/import)

    /// Parse the path, park the confirm, and let the panel answer it.
    pub(super) fn open_import_confirm(&mut self, command_text: &str, view: &mut AgentView) {
        let Some(input_path) = crate::export_share::path_command_argument(command_text, "/import")
        else {
            self.error_row("Usage: /import <path.jsonl>", view);
            return;
        };
        view.editor.set_text("");
        view.overlay = Some(Overlay::Confirm {
            panel: crate::confirm::ConfirmPanel::yes_no(
                "Import session",
                &format!("Replace current session with {input_path}?"),
            ),
            pending: PendingConfirm::Import { path: input_path },
        });
        self.dirty = true;
    }

    /// One key press while the confirm panel owns the frame.
    pub(super) fn handle_confirm_key(&mut self, key: KeyEvent, view: &mut AgentView) {
        let Some(id) = key_event_to_id(&key) else {
            return;
        };
        let action = {
            let Some(Overlay::Confirm { panel, .. }) = view.overlay.as_mut() else {
                return;
            };
            panel.handle_key(view.editor.keybindings(), &id)
        };
        match action {
            crate::confirm::ConfirmAction::None => {}
            crate::confirm::ConfirmAction::Cancel => view.overlay = None,
            crate::confirm::ConfirmAction::Select(option) => {
                if let Some(Overlay::Confirm { pending, .. }) = view.overlay.take() {
                    if option == "Yes" {
                        match pending {
                            PendingConfirm::Import { path } => self.run_import(path, None),
                            PendingConfirm::ImportCwdFallback { path, fallback_cwd } => {
                                self.run_import(path, Some(fallback_cwd));
                            }
                            PendingConfirm::Update => self.spawn_update(view),
                        }
                    }
                }
            }
        }
        self.dirty = true;
    }

    /// The import request off the UI loop, then its outcomes: the cancelled note, the typed
    /// error surfaces, and the successful rebuild + status.
    fn run_import(&mut self, input_path: String, cwd_override: Option<String>) {
        let client = self.client.clone();
        let request = DaemonCommand::ImportJsonl {
            id: None,
            active_session_id: self.active_session_id.clone(),
            input_path: input_path.clone(),
            cwd_override,
            rest: Map::default(),
        };
        let replaced_file = self.session_file.clone();
        self.run_off_loop("Importing the session…", async move {
            let response = client.request(request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.fold_import(response, input_path, replaced_file.as_deref(), view);
            }
        });
    }

    fn fold_import(
        &mut self,
        response: Result<pa_types::daemon::DaemonResponse>,
        input_path: String,
        replaced_file: Option<&str>,
        view: &mut AgentView,
    ) {
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                self.error_row(&format!("{error:#}"), view);
                return;
            }
        };
        if !response.success {
            let error = response.error.unwrap_or_default();
            match response.error_info {
                Some(pa_types::daemon::DaemonErrorInfo::SessionImportFileNotFound {
                    file_path,
                }) => {
                    self.error_row(
                        &format!("Failed to import session: File not found: {file_path}"),
                        view,
                    );
                }
                Some(pa_types::daemon::DaemonErrorInfo::MissingSessionCwd { issue }) => {
                    // The confirm carries the issue's text; `Yes` retries with the fallback
                    // cwd as the override.
                    let session_cwd = issue
                        .get("sessionCwd")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let fallback_cwd = issue
                        .get("fallbackCwd")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    view.overlay = Some(Overlay::Confirm {
                        panel: crate::confirm::ConfirmPanel::yes_no(
                            "Session cwd not found",
                            &format!(
                                "cwd from session file does not exist\n{session_cwd}\n\ncontinue in current cwd\n{fallback_cwd}"
                            ),
                        ),
                        pending: PendingConfirm::ImportCwdFallback {
                            path: input_path,
                            fallback_cwd,
                        },
                    });
                    self.dirty = true;
                }
                _ => {
                    self.error_row(&format!("Failed to import session: {error}"), view);
                }
            }
            return;
        }
        if response
            .data
            .as_ref()
            .and_then(|data| data.get("cancelled"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            self.note("Import cancelled", view);
            return;
        }
        self.forget_replaced_session_file(replaced_file);
        self.spawn_transcript_rebuild(view, move |ui, _| {
            let client = ui.client.clone();
            let request = ui.session_stats_command();
            ui.run_off_loop("Importing the session…", async move {
                let stats = super::ui_request(&client, request).await;
                move |ui: &mut SessionUi, view: &mut AgentView| {
                    if let Ok(stats) = stats {
                        ui.apply_session_stats(&stats);
                    }
                    // The transcript rebuild ran before the refresh, so the refreshed context
                    // usage rides the chrome through this tray rebuild — without it the tray
                    // keeps the pre-import usage until the next settled turn.
                    ui.rebuild_tray(view);
                    ui.note(&format!("Session imported from: {input_path}"), view);
                }
            });
        });
    }

    // Settings (/settings)

    /// Read the daemon state and the settings seam, then mount the menu.
    pub(super) async fn open_settings_menu(&mut self, view: &mut AgentView) {
        let Some(state) = self.connection_state(view).await else {
            return;
        };
        let settings = self.client_settings.clone();
        let mut values = crate::settings_menu::SettingsCurrentValues {
            autocompact: state
                .get("autoCompactionEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            steering_mode: state
                .get("steeringMode")
                .and_then(Value::as_str)
                .unwrap_or("all")
                .to_string(),
            follow_up_mode: state
                .get("followUpMode")
                .and_then(Value::as_str)
                .unwrap_or("one-at-a-time")
                .to_string(),
            thinking_level: state
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .map(str::to_string),
            available_thinking_levels: state
                .get("availableThinkingLevels")
                .and_then(Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            ..Default::default()
        };
        // A missing settings seam keeps the TS defaults.
        if let Some(settings) = &settings {
            values.compaction_threshold_percent = settings.compaction_threshold_percent();
            values.show_images = settings.show_images();
            values.auto_resize_images = settings.image_auto_resize();
            values.block_images = settings.block_images();
            values.skill_commands = settings.enable_skill_commands();
            values.builtin_skills = settings.enable_builtin_skills();
            values.harness_refinements = settings.harness_refinements();
            values.web_search_provider = settings.web_search_provider();
            values.prompt_cache_keepalive = settings.prompt_cache_keepalive();
            values.hardware_cursor = settings.show_hardware_cursor();
            values.emoji_shortcodes = settings.emoji_shortcodes();
            values.editor_padding = settings.editor_padding_x();
            values.autocomplete_max_visible = settings.autocomplete_max_visible();
            values.clear_on_shrink = settings.clear_on_shrink();
            values.terminal_progress = settings.show_terminal_progress();
            values.idle_eviction_minutes = settings.idle_eviction_minutes();
            values.mermaid = settings.mermaid_rendering_mode();
            values.quiet_startup = settings.quiet_startup();
            values.tree_filter_mode = settings.tree_filter_mode();
            values.warnings_anthropic_extra_usage = settings.warnings_anthropic_extra_usage();
            values.theme = settings.theme().unwrap_or_else(|| "prime".to_string());
            // The tier row preselects the saved default instead of the struct default.
            values.default_service_tier = settings.default_service_tier();
        } else {
            values.show_images = true;
            values.auto_resize_images = true;
            values.skill_commands = true;
            values.builtin_skills = true;
            values.harness_refinements = true;
            values.emoji_shortcodes = true;
            values.web_search_provider = "serper".to_string();
            values.prompt_cache_keepalive = true;
            values.idle_eviction_minutes = "90".to_string();
            values.mermaid = "streaming".to_string();
            values.tree_filter_mode = "user-only".to_string();
            values.warnings_anthropic_extra_usage = true;
            values.theme = "prime".to_string();
            // No settings seam: the tier row reads "default", never a blank value.
            values.default_service_tier = "default".to_string();
        }
        // The cached context only: a fresh resolve belongs to `/reload`,
        // so opening the menu never awaits a package resolve.
        let theme_ctx = self.resolved_theme_context();
        values.available_themes = crate::theme::available_theme_names(&theme_ctx);
        let rows = crate::settings_menu::settings_menu_rows(&values);
        view.overlay = Some(Overlay::Settings(crate::settings_menu::SettingsMenu::new(
            rows,
        )));
        self.track_menu_opened("settings", "command");
        self.dirty = true;
    }

    /// One key press while the settings menu is open.
    pub(super) async fn handle_settings_menu_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = {
            let Some(Overlay::Settings(menu)) = view.overlay.as_mut() else {
                return Ok(());
            };
            menu.handle_key(&id, view.editor.keybindings())
        };
        match action {
            // No-op closes: a bare None and Esc inside a submenu keep the menu open.
            crate::settings_menu::SettingsMenuAction::None
            | crate::settings_menu::SettingsMenuAction::SubmenuClosed => {}
            crate::settings_menu::SettingsMenuAction::Cancel => {
                view.overlay = None;
                self.theme_preview_active = false;
                if let Some(loaded) = self.pending_startup_theme.take() {
                    if !self.theme_override_applied {
                        view.theme = loaded.theme;
                        if let Some(warning) = loaded.warning {
                            view.push_entry(crate::chat::ChatEntry::Status {
                                text: format!("\u{26a0} {warning}"),
                                kind: StatusKind::Warning,
                            });
                        }
                    }
                }
            }
            crate::settings_menu::SettingsMenuAction::PreviewTheme { name } => {
                // Switch live without persisting or invalidating an in-flight
                // startup custom theme resolution.
                self.theme_preview_active = true;
                let theme_ctx = self.resolved_theme_context();
                view.theme = crate::app::load_theme_with_warning(&name, &theme_ctx).theme;
            }
            crate::settings_menu::SettingsMenuAction::RestoreTheme { name } => {
                // Closing the theme submenu without committing restores the
                // active theme without marking `theme_override_applied`; if an
                // in-flight startup resolve already landed during preview, apply
                // it now rather than falling back to a cold-cache `prime`.
                self.theme_preview_active = false;
                if let Some(loaded) = self.pending_startup_theme.take() {
                    if !self.theme_override_applied {
                        view.theme = loaded.theme;
                        if let Some(warning) = loaded.warning {
                            view.push_entry(crate::chat::ChatEntry::Status {
                                text: format!("\u{26a0} {warning}"),
                                kind: StatusKind::Warning,
                            });
                        }
                    }
                } else {
                    let theme_ctx = self.resolved_theme_context();
                    view.theme = crate::app::load_theme_with_warning(&name, &theme_ctx).theme;
                }
            }
            crate::settings_menu::SettingsMenuAction::Change { id, value } => {
                self.apply_settings_change(id, &value, view).await;
            }
        }
        self.dirty = true;
        Ok(())
    }

    /// One settings row's change: daemon commands for session-owned switches,
    /// the settings seam for persisted preferences.
    pub(super) async fn apply_settings_change(
        &mut self,
        id: &str,
        value: &str,
        view: &mut AgentView,
    ) {
        match id {
            "autocompact-threshold" => {
                if let Some(settings) = &self.client_settings {
                    let result = value
                        .parse::<f64>()
                        .map_err(anyhow::Error::from)
                        .and_then(|percent| settings.set_compaction_threshold_percent(percent));
                    if let Err(error) = result {
                        self.error_row(&format!("{error:#}"), view);
                    }
                }
            }
            "autocompact" => {
                self.daemon_switch(
                    DaemonCommand::SetAutoCompaction {
                        id: None,
                        active_session_id: self.active_session_id.clone(),
                        enabled: value == "true",
                        rest: Map::default(),
                    },
                    view,
                )
                .await;
            }
            "show-images" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_show_images(value == "true") {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                self.show_images = value == "true";
                view.show_images = value == "true";
            }
            "auto-resize-images" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_image_auto_resize(enabled),
                    value,
                    view,
                );
            }
            "block-images" => {
                self.persist_bool_setting(
                    |settings, blocked| settings.set_block_images(blocked),
                    value,
                    view,
                );
            }
            "skill-commands" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_enable_skill_commands(enabled),
                    value,
                    view,
                );
                // The cached skill list re-applies under the new setting value (no daemon
                // round trip).
                let enabled = self
                    .client_settings
                    .as_ref()
                    .is_some_and(|settings| settings.enable_skill_commands());
                let skills = if enabled {
                    self.skill_commands_cache.clone()
                } else {
                    Vec::new()
                };
                view.editor.set_autocomplete_skill_commands(skills);
                self.dirty = true;
            }
            "prompt-cache-keepalive" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_prompt_cache_keepalive(enabled),
                    value,
                    view,
                );
            }
            "harness-refinements" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_harness_refinements(enabled),
                    value,
                    view,
                );
            }
            "web-search-provider" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_web_search_provider(value) {
                        self.error_row(&format!("{error:#}"), view);
                    }
                }
            }
            "builtin-skills" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_enable_builtin_skills(enabled),
                    value,
                    view,
                );
                // The toggle takes effect after a reload; the menu stays open while it runs.
                self.start_reload();
            }
            "show-hardware-cursor" => {
                // A failed persist changes nothing: the live flag flips only when the
                // setting actually persisted.
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_show_hardware_cursor(value == "true") {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                // The very next frame shows or hides the hardware cursor at the focused
                // caret.
                view.show_hardware_cursor = value == "true";
            }
            "emoji-shortcodes" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_emoji_shortcodes(value == "true") {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                view.editor.set_emoji_shortcodes(value == "true");
            }
            "editor-padding" => {
                if let Some(settings) = &self.client_settings {
                    if let Ok(padding) = value.parse::<u64>() {
                        if let Err(error) = settings.set_editor_padding_x(padding) {
                            self.error_row(&format!("{error:#}"), view);
                        }
                    }
                }
            }
            "autocomplete-max-visible" => {
                if let Some(settings) = &self.client_settings {
                    if let Ok(max_visible) = value.parse::<u64>() {
                        if let Err(error) = settings.set_autocomplete_max_visible(max_visible) {
                            self.error_row(&format!("{error:#}"), view);
                        }
                    }
                }
            }
            "clear-on-shrink" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_clear_on_shrink(enabled),
                    value,
                    view,
                );
            }
            "terminal-progress" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_show_terminal_progress(enabled),
                    value,
                    view,
                );
            }
            "idle-eviction-minutes" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_idle_eviction_minutes(value) {
                        self.error_row(&format!("{error:#}"), view);
                    }
                }
            }
            "steering-mode" => {
                self.daemon_switch(
                    DaemonCommand::SetSteeringMode {
                        id: None,
                        active_session_id: self.active_session_id.clone(),
                        mode: serde_json::Value::String(value.to_string()),
                        rest: Map::default(),
                    },
                    view,
                )
                .await;
                // Refresh the steering-mode cache the queued-input event reads, so a
                // submission right after the switch reports the new mode.
                let _ = self.connection_state(view).await;
            }
            "follow-up-mode" => {
                self.daemon_switch(
                    DaemonCommand::SetFollowUpMode {
                        id: None,
                        active_session_id: self.active_session_id.clone(),
                        mode: serde_json::Value::String(value.to_string()),
                        rest: Map::default(),
                    },
                    view,
                )
                .await;
            }
            "transport" => {
                let Ok(transport) = serde_json::from_value::<pa_types::ai::Transport>(
                    serde_json::Value::String(value.to_string()),
                ) else {
                    return;
                };
                self.daemon_switch(
                    DaemonCommand::SetTransport {
                        id: None,
                        active_session_id: self.active_session_id.clone(),
                        transport,
                        rest: Map::default(),
                    },
                    view,
                )
                .await;
            }
            "default-service-tier" => {
                // Persist the default tier (new sessions start on it), then apply it to
                // the running session through the same daemon tier switch `/tier` uses.
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_default_service_tier(value) {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                let tier = match serde_json::from_value::<pa_types::ai::ServiceTier>(Value::String(
                    value.to_string(),
                )) {
                    Ok(tier) => tier,
                    Err(error) => {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                };
                let switched = self
                    .bounded_request(
                        Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                        DaemonCommand::SetServiceTier {
                            id: None,
                            active_session_id: self.active_session_id.clone(),
                            service_tier: Some(tier),
                            rest: Map::default(),
                        },
                    )
                    .await;
                if let Err(error) = switched {
                    self.error_row(&format!("{error:#}"), view);
                    return;
                }
                // The status row reports what the session actually applied; a state read
                // that fails or omits the tier shows no success row.
                let Some(state) = self.connection_state(view).await else {
                    return;
                };
                let Some(applied) = state
                    .get("serviceTier")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    return;
                };
                self.service_tier = Some(applied.clone());
                view.chrome.service_tier = Some(applied.clone());
                self.update_model_eligibility_filters(view);
                self.note(
                    &format!("Default service tier: {value} (session: {applied})"),
                    view,
                );
            }

            "mermaid-rendering" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_mermaid_rendering_mode(value) {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                // A live toggle updates the chat markdown render mode and
                // invalidates layout through `LayoutOptions`: open chat
                // diagrams repaint without waiting for the next reflow.
                let mode = crate::markdown::MermaidMode::from_wire_name(value);
                self.mermaid_mode = mode;
                view.mermaid_mode = mode;
                self.dirty = true;
            }
            "quiet-startup" => {
                self.persist_bool_setting(
                    |settings, quiet| settings.set_quiet_startup(quiet),
                    value,
                    view,
                );
            }
            "tree-filter-mode" => {
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_tree_filter_mode(value) {
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                // The `/tree` selector reads the live field.
                self.tree_filter_mode = crate::tree_list::filter_mode_from_str(value);
            }
            "warnings-anthropic-extra-usage" => {
                self.persist_bool_setting(
                    |settings, enabled| settings.set_warnings_anthropic_extra_usage(enabled),
                    value,
                    view,
                );
            }
            "thinking" => {
                self.apply_thinking_level(value);
            }
            "theme" => {
                // Submenu is closed regardless of whether persistence succeeds.
                self.theme_preview_active = false;
                if let Some(settings) = &self.client_settings {
                    if let Err(error) = settings.set_theme(value) {
                        let restored_name = settings.theme().unwrap_or_else(|| "prime".to_string());
                        if let Some(Overlay::Settings(menu)) = &mut view.overlay {
                            menu.set_row_current("theme", restored_name.clone());
                        }
                        if let Some(loaded) = self.pending_startup_theme.take() {
                            if !self.theme_override_applied {
                                view.theme = loaded.theme;
                                if let Some(warning) = loaded.warning {
                                    view.push_entry(crate::chat::ChatEntry::Status {
                                        text: format!("\u{26a0} {warning}"),
                                        kind: StatusKind::Warning,
                                    });
                                }
                            }
                        } else {
                            let theme_ctx = self.resolved_theme_context();
                            view.theme =
                                crate::app::load_theme_with_warning(&restored_name, &theme_ctx)
                                    .theme;
                        }
                        self.error_row(&format!("{error:#}"), view);
                        return;
                    }
                }
                self.theme_override_applied = true;
                self.pending_startup_theme = None;
                let theme_ctx = self.resolved_theme_context();
                let loaded = crate::app::load_theme_with_warning(value, &theme_ctx);
                view.theme = loaded.theme;
                if let Some(warning) = loaded.warning {
                    self.note_as(&warning, StatusKind::Warning, view);
                }
            }
            other => {
                self.error_row(&format!("Unknown setting: {other}"), view);
            }
        }
    }

    /// Persist one boolean row through the settings seam, surfacing errors.
    fn persist_bool_setting(
        &mut self,
        set: impl FnOnce(&dyn crate::client_settings::ClientSettings, bool) -> anyhow::Result<()>,
        value: &str,
        view: &mut AgentView,
    ) {
        if let Some(settings) = &self.client_settings {
            if let Err(error) = set(settings.as_ref(), value == "true") {
                self.error_row(&format!("{error:#}"), view);
            }
        }
    }

    /// A session-switch daemon command: the result never blocks the menu.
    async fn daemon_switch(&mut self, command: DaemonCommand, view: &mut AgentView) {
        if let Err(error) = self
            .bounded_request(Duration::from_millis(UI_REQUEST_TIMEOUT_MS), command)
            .await
        {
            self.error_row(&format!("{error:#}"), view);
        }
    }

    // Fast mode, depth, and reload (/fast, /rlm-max-depth, /reload)

    /// Toggle the priority service tier. TS serializes toggles through a queue; here the loop
    /// holds input while the switch runs, so toggles cannot interleave.
    pub(super) fn handle_fast_command(&mut self, view: &mut AgentView) {
        const UNAVAILABLE: &str = "Fast mode requires GPT-5.4, GPT-5.5, or GPT-5.6 with ChatGPT or OpenAI API key authentication";
        let eligible = self
            .current_model_entry(view)
            .is_some_and(pa_types::ai::supports_fast_mode);
        if !eligible {
            self.note(UNAVAILABLE, view);
            return;
        }
        // Read the current tier (priority = on) and flip it; the refresh after the
        // switch confirms the daemon's tier.
        let enabled = self.service_tier.as_deref() == Some("priority");
        let target = if enabled { "default" } else { "priority" };
        let tier = match serde_json::from_value::<pa_types::ai::ServiceTier>(
            serde_json::Value::String(target.to_string()),
        ) {
            Ok(tier) => tier,
            Err(error) => {
                self.error_row(&format!("{error:#}"), view);
                return;
            }
        };
        self.switch_service_tier(tier, |ui: &mut SessionUi, state, view: &mut AgentView| {
            if let Some(tier) = state
                .as_ref()
                .and_then(|state| state.get("serviceTier"))
                .and_then(Value::as_str)
            {
                ui.service_tier = Some(tier.to_string());
            }
            // The tray badge and the `/tier` completions follow the applied tier.
            view.chrome.service_tier.clone_from(&ui.service_tier);
            ui.update_model_eligibility_filters(view);
            let on = ui.service_tier.as_deref() == Some("priority");
            ui.note(
                &format!("Fast mode: {}", if on { "on" } else { "off" }),
                view,
            );
        });
    }

    /// Switch the session's service tier off the UI loop (`/fast`, `/tier`). The switch answers no
    /// state, so the same task re-reads the connection state and `then` folds it (`None` when the
    /// read failed, already noted); a refused switch renders the error row instead.
    pub(super) fn switch_service_tier<F>(&mut self, tier: pa_types::ai::ServiceTier, then: F)
    where
        F: FnOnce(&mut SessionUi, Option<Value>, &mut AgentView) + Send + 'static,
    {
        let client = self.client.clone();
        let switch = DaemonCommand::SetServiceTier {
            id: None,
            active_session_id: self.active_session_id.clone(),
            service_tier: Some(tier),
            rest: Map::default(),
        };
        let read = DaemonCommand::GetConnectionState {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        self.run_off_loop("Setting the service tier…", async move {
            let state = match super::ui_request(&client, switch).await {
                Ok(_) => Ok(super::ui_request(&client, read).await),
                Err(error) => Err(error),
            };
            move |ui: &mut SessionUi, view: &mut AgentView| match state {
                Ok(reply) => {
                    let state = ui.apply_connection_state(reply, view);
                    then(ui, state, view);
                }
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// A missing argument reports the depth and its source; `<int> [--global]`
    /// sets the per-chat depth immediately and optionally the global default.
    pub(super) fn handle_rlm_max_depth_command(&mut self, view: &mut AgentView, args: &str) {
        let tokens: Vec<&str> = if args.is_empty() {
            Vec::new()
        } else {
            args.split_whitespace().collect()
        };
        if tokens.is_empty() {
            let client = self.client.clone();
            let request = DaemonCommand::GetRlmMaxDepthStatus {
                id: None,
                active_session_id: self.active_session_id.clone(),
                rest: Map::default(),
            };
            self.run_off_loop("Reading the RLM max depth…", async move {
                let status = super::ui_request(&client, request).await;
                move |ui: &mut SessionUi, view: &mut AgentView| match status {
                    Ok(data) => {
                        let depth = data.get("maxDepth").and_then(Value::as_u64).unwrap_or(0);
                        let source = data
                            .get("source")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        ui.plain_row(&format!("RLM max depth: {depth} ({source})"), view);
                    }
                    Err(error) => ui.error_row(&format!("{error:#}"), view),
                }
            });
            return;
        }
        let global = tokens.get(1) == Some(&"--global");
        let valid = tokens.len() <= if global { 2 } else { 1 }
            && tokens[0].chars().all(|c| c.is_ascii_digit());
        if !valid {
            self.note_as(
                "Usage: /rlm-max-depth [<non-negative integer> [--global]]",
                StatusKind::Warning,
                view,
            );
            return;
        }
        let Ok(max_depth) = tokens[0].parse::<u64>() else {
            self.note_as(
                "RLM max depth must be a non-negative integer.",
                StatusKind::Warning,
                view,
            );
            return;
        };
        let client = self.client.clone();
        let request = DaemonCommand::SetRlmMaxDepth {
            id: None,
            active_session_id: self.active_session_id.clone(),
            max_depth,
            global: Some(global),
            rest: Map::default(),
        };
        self.run_off_loop("Setting the RLM max depth…", async move {
            let set = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match set {
                Ok(data) => {
                    let saved = data
                        .get("globalSaved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    ui.plain_row(
                        &format!(
                            "RLM max depth set: {max_depth}{}",
                            if saved {
                                " and saved as global default"
                            } else {
                                ""
                            }
                        ),
                        view,
                    );
                    if let Some(error) = data.get("globalError").and_then(Value::as_str) {
                        ui.error_row(
                            &format!("RLM max depth set for this chat, but the global default was not saved: {error}"),
                            view,
                        );
                    }
                }
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// The Ctrl+O cycle saves the new level as the global `chatDetail` setting, so every later chat
    /// opens at it. A failed save lands only in the settings store's diagnostics.
    pub(crate) fn save_chat_detail(&self, view: &AgentView) {
        if let Some(settings) = &self.client_settings {
            let _ = settings.set_chat_detail(view.detail.wire_name());
        }
    }

    /// `/reload`: the reload box replaces the editor while the daemon reload runs.
    pub(super) fn handle_reload_command(&mut self, view: &mut AgentView) -> Result<()> {
        view.overlay = Some(Overlay::Reload(
            "Reloading keybindings, skills, prompts, themes...".to_string(),
        ));
        self.start_reload();
        Ok(())
    }

    /// Start the daemon reload; the run loop folds the outcome in when it lands.
    fn start_reload(&mut self) {
        self.dirty = true;
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let notes = self.reload_notes.clone();
        let client_settings = self.client_settings.clone();
        let task = tokio::spawn(async move {
            let daemon_result = client
                .request_ok(DaemonCommand::Reload {
                    id: None,
                    active_session_id,
                    rest: Map::default(),
                })
                .await
                .map(|data| {
                    data.get("catalogWarning")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .map_err(|error| format!("{error:#}"));
            let outcome = match daemon_result {
                Ok(catalog_warning) => {
                    let theme_context = match client_settings {
                        Some(settings) => tokio::task::spawn_blocking(move || {
                            settings.reload_settings();
                            settings.refresh_theme_context()
                        })
                        .await
                        .unwrap_or_default(),
                        None => crate::theme::ThemeLoadContext::default(),
                    };
                    Ok(ReloadOutcome {
                        catalog_warning,
                        theme_context,
                    })
                }
                Err(error) => Err(error),
            };
            let _ = notes.send(outcome);
        });
        self.reload = Some(task);
    }

    /// Drop the box, re-read the user keybindings and theme, refresh the model
    /// catalog, and surface the status row.
    pub(crate) async fn apply_reload_outcome(&mut self, outcome: ReloadNote, view: &mut AgentView) {
        self.reload = None;
        view.close_overlay_if(|overlay| matches!(overlay, Overlay::Reload(_)));
        match outcome {
            Ok(ReloadOutcome {
                catalog_warning,
                theme_context,
            }) => {
                // The view rebuilds from the durable session store, so client status rows
                // drop exactly like the TS re-mount.
                self.rebuild_transcript(view).await;
                // The Rust editor consumes the keybinding set, so the reloaded manager
                // replaces it.
                let mut keybindings = view.editor.keybindings().clone();
                keybindings.reload();
                view.editor.set_keybindings(keybindings);
                let mut theme_warning = None;
                let theme_name = self
                    .client_settings
                    .as_ref()
                    .and_then(|settings| settings.theme());
                if let Some(name) = theme_name {
                    self.theme_override_applied = true;
                    self.pending_startup_theme = None;
                    let loaded = crate::app::load_theme_with_warning(&name, &theme_context);
                    view.theme = loaded.theme;
                    theme_warning = loaded.warning;
                }
                // Mark the client's cached model catalog stale and pull the
                // daemon's freshly force-refreshed snapshot.
                self.models_fetched_at = None;
                self.spawn_model_catalog_refresh();
                // The same refresh re-fetches the slash-command catalog (skills may have
                // changed).
                self.spawn_command_catalog_refresh();
                // Tracked, so a back-to-back status rewrites it in place.
                match catalog_warning {
                    Some(warning) => {
                        self.note_as(
                            &format!("Reloaded keybindings, skills, prompts, themes ({warning})"),
                            StatusKind::Warning,
                            view,
                        );
                    }
                    None => {
                        self.note("Reloaded keybindings, skills, prompts, themes", view);
                    }
                }
                if let Some(warning) = theme_warning {
                    // Push as a separate row after the reload status so the
                    // confirmation note never overwrites the warning.
                    view.push_entry(crate::chat::ChatEntry::Status {
                        text: warning,
                        kind: StatusKind::Warning,
                    });
                    self.last_status_index = None;
                }
            }
            Err(error) => {
                self.error_row(&format!("Reload failed: {error}"), view);
            }
        }
        self.dirty = true;
    }
}
