//! The `/model` catalog's TTL-gated refresh and landed-catalog fold,
//! the picker's open/key handling, and the model/thinking-level application
//! paths.
use super::{
    effort_picker, key_event_to_id, streaming_tray_hint, AgentView, CurrentModel, CycleDirection,
    DaemonCommand, Duration, KeyEvent, Map, ModelPicker, ModelPickerAction, ModelPickerOptions,
    Overlay, Result, SessionUi, SetModelOutcome, UI_REQUEST_TIMEOUT_MS,
};
use crate::provider_auth::{
    PRIME_INFERENCE_COMPILED_FALLBACK_MODEL_ID, PRIME_INFERENCE_DEFAULT_MODEL_ID,
    PRIME_INFERENCE_PROVIDER_ID,
};
use serde_json::Value;

/// How long a fetched model catalog stays fresh; a `/model` open past it
/// refreshes again in the background.
const MODEL_CATALOG_REFRESH_TTL: std::time::Duration = std::time::Duration::from_mins(1);

/// A landed `get_model_catalog` refresh: the full catalog and the providers
/// with configured auth.
pub(crate) struct ModelCatalogUpdate {
    pub models: Vec<pa_types::ai::Model>,
    pub configured_providers: std::collections::HashSet<String>,
}

impl SessionUi {
    /// The catalog entry for the current model (the `/fast` eligibility check needs the provider
    /// and api): the provider-aware match of [`find_current_model_entry`].
    pub(super) fn current_model_entry(&self, view: &AgentView) -> Option<&pa_types::ai::Model> {
        let model_id = view.chrome.model_id.as_deref()?;
        find_current_model_entry(
            &self.model_catalog,
            view.chrome.model_provider.as_deref(),
            model_id,
        )
    }

    /// Open the `/model` picker over the cached catalog, its search prefilled with `search`. The
    /// effort row seeds from the session's live level, read off the UI loop before the picker
    /// mounts. A catalog refresh fires in the background when the snapshot is stale and lands
    /// into the open picker.
    pub(super) fn open_model_picker(&mut self, search: &str) {
        let client = self.client.clone();
        let request = DaemonCommand::GetConnectionState {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        let search = search.to_string();
        self.run_off_loop("Opening the model picker…", async move {
            let reply = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                let state = ui.apply_connection_state(reply, view);
                ui.mount_model_picker(state.as_ref(), &search, view);
            }
        });
    }

    fn mount_model_picker(&mut self, state: Option<&Value>, search: &str, view: &mut AgentView) {
        let current = self.current_model(view);
        let thinking_level = self.picker_initial_thinking_level(current.as_ref(), state);
        let options = ModelPickerOptions {
            models: self.model_catalog.clone(),
            current,
            configured_providers: self.model_configured_providers.clone(),
            recent_models: self.model_recent_models.clone(),
            thinking_level,
            viewport_rows: picker_viewport_rows(view.terminal_rows()),
        };
        // Always open the menu (an empty catalog renders the empty panel).
        let crate::model_picker::ModelCommandOutcome::Open(picker) =
            ModelPicker::open(options, search);
        view.overlay = Some(Overlay::ModelPicker(*picker));
        self.dirty = true;
        let force = !search.trim().is_empty();
        if self.model_refresh_due(force) {
            self.spawn_model_catalog_refresh();
        }
    }

    /// The tray override label: the Ctrl+C exit hint while armed, else the streaming follow-up hint
    /// while the agent streams with a draft.
    pub(crate) fn tray_override(&self, view: &AgentView) -> Option<String> {
        if self.ctrl_c_hint_visible() {
            let key = self.keybindings.display_or("app.clear", "Ctrl+C");
            return Some(format!("Press {key} again to exit"));
        }
        if let Some(status) = self.command_status() {
            return Some(status.to_string());
        }
        streaming_tray_hint(
            &self.keybindings,
            self.run_busy(),
            &view.editor.get_expanded_text(),
        )
    }

    pub(super) fn handle_model_picker_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::ModelPicker(picker)) => {
                Some(picker.handle_key(&id, view.editor.keybindings()))
            }
            _ => None,
        };
        match action {
            Some(ModelPickerAction::None) | None => {}
            Some(ModelPickerAction::Cancel) => {
                view.overlay = None;
                self.picker_restored_draft = false;
                self.dirty = true;
            }
            Some(ModelPickerAction::Apply(applied)) => {
                view.overlay = None;
                // Applying fulfills the command either way, so the editor clears (a Cancel keeps
                // the partial), except the browse-restore path: the user's restored draft stays.
                if self.picker_restored_draft {
                    self.picker_restored_draft = false;
                } else {
                    view.editor.set_text("");
                }
                // The daemon is the source of truth: the local snapshot can lag an
                // external credential change, so the switch is sent first and the typed
                // refusal routes the sign-in flow.
                let work = self.model_switch_work(
                    &applied.provider,
                    &applied.model_id,
                    applied.effort.clone(),
                );
                let auth = self.provider_auth.clone();
                self.run_off_loop("Switching the model…", async move {
                    let switch = work.await;
                    // The typed refusal mounts the `/login` menu: its rows load with the switch.
                    let login_rows = match (&switch, auth) {
                        (ModelSwitch::NeedsSignIn, Some(auth)) => {
                            Some(auth.0.login_options().await)
                        }
                        _ => None,
                    };
                    move |ui: &mut SessionUi, view: &mut AgentView| {
                        // The selection routes to the sign-in flow and applies after the login
                        // lands.
                        if let SetModelOutcome::NeedsSignIn = ui.fold_model_switch(switch, view) {
                            ui.begin_model_sign_in(&applied, login_rows, view);
                        }
                    }
                });
            }
        }
        self.update_model_eligibility_filters(view);
        Ok(())
    }

    /// The session's current model, resolved with the same provider-aware match as
    /// [`Self::current_model_entry`].
    fn current_model(&self, view: &AgentView) -> Option<CurrentModel> {
        let model = self.current_model_entry(view)?;
        Some(CurrentModel {
            provider: model.provider.clone(),
            model_id: model.id.clone(),
        })
    }

    /// Fire a background `get_model_catalog` refresh: the response lands through the run loop's
    /// channel, and failures leave the current snapshot alone.
    pub(crate) fn spawn_model_catalog_refresh(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let updates = self.catalog_updates.clone();
        tokio::spawn(async move {
            let Ok(value) = client
                .request_ok(DaemonCommand::GetModelCatalog {
                    id: None,
                    active_session_id,
                    rest: Map::default(),
                })
                .await
            else {
                // Fail silently; the picker catalog stays as it is.
                return;
            };
            let _ = updates.send(parse_model_catalog_update(&value));
        });
    }

    /// Whether the catalog refresh is due: forced, never fetched, or older
    /// than the TTL.
    pub(crate) fn model_refresh_due(&self, force: bool) -> bool {
        force
            || match self.models_fetched_at {
                None => true,
                Some(fetched) => fetched.elapsed() > MODEL_CATALOG_REFRESH_TTL,
            }
    }

    /// Fold a landed catalog refresh into the session and any open picker.
    pub(crate) fn apply_model_catalog(&mut self, update: ModelCatalogUpdate, view: &mut AgentView) {
        self.model_catalog = update.models;
        self.model_configured_providers = update.configured_providers;
        self.models_fetched_at = Some(std::time::Instant::now());
        let current = self.current_model(view);
        if let Some(Overlay::ModelPicker(picker)) = view.overlay.as_mut() {
            picker.update_state(
                current,
                self.model_catalog.clone(),
                self.model_configured_providers.clone(),
            );
        }
        self.update_model_eligibility_filters(view);
        self.dirty = true;
    }

    /// The picker's effort seed: the session's live level for a reasoning current model, else the
    /// settings default (`"medium"` when unset).
    fn picker_initial_thinking_level(
        &self,
        current: Option<&CurrentModel>,
        state: Option<&Value>,
    ) -> Option<pa_types::ai::ModelThinkingLevel> {
        let reasoning = current.and_then(|current| {
            self.model_catalog
                .iter()
                .find(|model| model.provider == current.provider && model.id == current.model_id)
                .map(|model| model.reasoning)
        });
        if reasoning == Some(true) {
            return state
                .and_then(|state| state.get("thinkingLevel"))
                .and_then(Value::as_str)
                .and_then(pa_types::ai::thinking_level_from_str);
        }
        self.default_thinking_level
            .as_deref()
            .and_then(pa_types::ai::thinking_level_from_str)
            .or(Some(pa_types::ai::ModelThinkingLevel::Medium))
    }

    /// The daemon half of a model switch, runnable off the UI loop: `set_model`, then the picked
    /// effort, then ONE `get_state` read the fold reuses for the label, the tray effort suffix,
    /// and the Anthropic warning's session marker (neither setter answers the applied level: the
    /// daemon clamps it to the new model).
    fn model_switch_work(
        &self,
        provider: &str,
        model_id: &str,
        effort: Option<String>,
    ) -> impl std::future::Future<Output = ModelSwitch> + Send + 'static {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let warning_auth = self.anthropic_warning_auth(Some(provider));
        let provider = provider.to_string();
        let model_id = model_id.to_string();
        async move {
            let switch = DaemonCommand::SetModel {
                id: None,
                active_session_id: active_session_id.clone(),
                provider: provider.clone(),
                model_id: model_id.clone(),
                rest: Map::default(),
            };
            if let Err(error) = super::ui_request(&client, switch).await {
                if crate::daemon_client::rejected_provider_unauthenticated(&error).is_some() {
                    return ModelSwitch::NeedsSignIn;
                }
                return ModelSwitch::Failed(error);
            }
            let effort = match effort {
                Some(level) => {
                    let applied = super::ui_request(
                        &client,
                        set_thinking_level_command(active_session_id.clone(), &level),
                    )
                    .await
                    .map(drop);
                    Some((level, applied))
                }
                None => None,
            };
            let anthropic_warning = match warning_auth {
                Some(auth) => auth.0.anthropic_subscription_warning().await,
                None => None,
            };
            let state = super::ui_request(&client, get_state_command(active_session_id)).await;
            ModelSwitch::Switched {
                provider,
                model_id,
                effort,
                state,
                anthropic_warning,
            }
        }
    }

    /// Fold a landed model switch: the label, the `Model: <id>` row, the Anthropic warning, then
    /// the picked effort's `Thinking level: <level>` row. The typed provider-unauthenticated
    /// refusal is the caller's sign-in route; every other failure surfaces as the error row.
    fn fold_model_switch(&mut self, switch: ModelSwitch, view: &mut AgentView) -> SetModelOutcome {
        let (provider, model_id, effort, state, anthropic_warning) = match switch {
            ModelSwitch::Switched {
                provider,
                model_id,
                effort,
                state,
                anthropic_warning,
            } => (provider, model_id, effort, state.ok(), anthropic_warning),
            ModelSwitch::NeedsSignIn => return SetModelOutcome::NeedsSignIn,
            ModelSwitch::Failed(error) => {
                self.error_row(&format!("{error:#}"), view);
                return SetModelOutcome::Failed;
            }
        };
        // The create path's runtime config carries the picked model, so `/new` sessions start on
        // it too.
        self.model_selection.provider = Some(provider.clone());
        self.model_selection.model = Some(model_id.clone());
        self.apply_switched_model_label(&provider, &model_id, state.as_ref(), view);
        self.note(&format!("Model: {model_id}"), view);
        if let Some(warning) = anthropic_warning {
            let already_shown = state
                .as_ref()
                .is_some_and(super::notes::anthropic_warning_marked);
            self.fold_anthropic_subscription_warning(warning, already_shown, view);
        }
        if let Some((level, applied)) = effort {
            match applied {
                Ok(()) => {
                    // The state read failed: render the requested level, never the previous
                    // model's stale suffix.
                    if state.is_none() {
                        view.chrome.thinking_suffix = pa_types::ai::thinking_level_from_str(&level)
                            .map(|parsed| parsed.wire_name().to_string());
                    }
                    self.note(&format!("Thinking level: {level}"), view);
                }
                Err(error) => self.error_row(&format!("{error:#}"), view),
            }
        }
        self.update_model_eligibility_filters(view);
        SetModelOutcome::Switched
    }

    /// The onboarding default-model apply through the same switch as the picker, inline (the
    /// onboarding phase runs before the UI loop). A refusal after the just-completed sign-in keeps
    /// the flow moving (never a second sign-in route).
    pub(crate) async fn apply_model_selection(
        &mut self,
        provider: &str,
        model_id: &str,
        view: &mut AgentView,
    ) {
        let switch = self.model_switch_work(provider, model_id, None).await;
        self.fold_signed_in_model_switch(switch, provider, view);
    }

    /// The parked sign-in's retry after its login landed: the same switch as the picker, off the
    /// UI loop, with the parked effort applied only after the switch lands.
    pub(super) fn retry_model_switch(
        &mut self,
        provider: String,
        model_id: &str,
        effort: Option<String>,
    ) {
        let work = self.model_switch_work(&provider, model_id, effort);
        self.run_off_loop("Switching the model…", async move {
            let switch = work.await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.fold_signed_in_model_switch(switch, &provider, view);
            }
        });
    }

    /// A switch that follows a completed sign-in: a provider that still refuses gets the
    /// post-login re-check message, never a second sign-in route.
    fn fold_signed_in_model_switch(
        &mut self,
        switch: ModelSwitch,
        provider: &str,
        view: &mut AgentView,
    ) {
        if let SetModelOutcome::NeedsSignIn = self.fold_model_switch(switch, view) {
            self.error_row(
                &format!("Authentication completed, but {provider} is still unavailable."),
                view,
            );
        }
    }

    /// Reads the daemon's current catalog snapshot. When neither the default nor the
    /// compiled fallback Prime Inference model is listed in the snapshot (a switch to
    /// an unlisted model fails with `"Model not found"`), skips `set_model` and syncs
    /// the footer from `get_state`. When one is listed or `get_model_catalog` fails,
    /// applies the preferred default via [`Self::apply_model_selection`].
    pub(crate) async fn apply_prime_inference_default_model(&mut self, view: &mut AgentView) {
        let catalog = self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::GetModelCatalog {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await;
        let Ok(value) = catalog else {
            self.apply_model_selection(
                PRIME_INFERENCE_PROVIDER_ID,
                PRIME_INFERENCE_DEFAULT_MODEL_ID,
                view,
            )
            .await;
            return;
        };
        let update = parse_model_catalog_update(&value);
        self.apply_model_catalog(update, view);
        let preferred_id = [
            PRIME_INFERENCE_DEFAULT_MODEL_ID,
            PRIME_INFERENCE_COMPILED_FALLBACK_MODEL_ID,
        ]
        .into_iter()
        .find(|candidate| {
            self.model_catalog.iter().any(|model| {
                model.provider == PRIME_INFERENCE_PROVIDER_ID && model.id == *candidate
            })
        });
        if let Some(model_id) = preferred_id {
            self.apply_model_selection(PRIME_INFERENCE_PROVIDER_ID, model_id, view)
                .await;
            return;
        }
        let state = self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::GetState {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await;
        if let Ok(data) = state {
            if apply_state_model_label(view, &data, /*fallback*/ None) {
                self.sync_context_window(Some(&data), view);
                self.update_model_eligibility_filters(view);
                self.dirty = true;
            }
        }
    }

    /// Refresh the cached active model context window from a `get_state`
    /// payload (falling back to the local model catalog), rescaling any
    /// currently displayed tray context gauge to the new model's window.
    fn sync_context_window(&mut self, state: Option<&Value>, view: &mut AgentView) {
        let window = state
            .and_then(|data| {
                data.get("contextUsage")
                    .and_then(crate::chrome::ContextUsage::window_from_wire)
                    .or_else(|| {
                        data.get("model")
                            .and_then(|model| model.get("contextWindow"))
                            .and_then(Value::as_u64)
                            .filter(|&w| w > 0)
                    })
            })
            .or_else(|| {
                self.current_model_entry(view)
                    .map(|model| model.context_window)
                    .filter(|&w| w > 0)
            });
        if let Some(window) = window {
            self.context_window = Some(window);
            if let Some(context) = self.context.as_mut() {
                context.context_window = window;
                view.chrome.context = Some(*context);
            }
        }
    }

    /// Cycle within the available catalog off the UI loop. A `null` answer means "no other model";
    /// the status names the provider (`Model: provider/id`, unlike the picker's `Model: <id>`).
    pub(super) fn cycle_model(&mut self, direction: CycleDirection) {
        let client = self.client.clone();
        let request = DaemonCommand::CycleModel {
            id: None,
            active_session_id: self.active_session_id.clone(),
            direction: Some(direction),
            rest: Map::default(),
        };
        self.run_off_loop("Switching the model…", async move {
            let cycled = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| ui.fold_model_cycle(cycled, view)
        });
    }

    /// The cycle answers the switched model with its clamped level, so the label and the tray's
    /// effort suffix fold straight from the reply.
    fn fold_model_cycle(&mut self, cycled: Result<Value>, view: &mut AgentView) {
        match cycled {
            Ok(Value::Null) => {
                self.note("No other models available to cycle", view);
                return;
            }
            Ok(data) => {
                let model = data.get("model");
                let provider = model
                    .and_then(|model| model.get("provider"))
                    .and_then(Value::as_str);
                let model_id = model
                    .and_then(|model| model.get("id"))
                    .and_then(Value::as_str);
                let Some((provider, model_id)) = provider.zip(model_id) else {
                    self.error_row("the cycle answer carried no model", view);
                    return;
                };
                self.model_selection.provider = Some(provider.to_string());
                self.model_selection.model = Some(model_id.to_string());
                let status = format!("Model: {provider}/{model_id}");
                apply_state_model_label(view, &data, None);
                self.sync_context_window(Some(&data), view);
                self.note(&status, view);
            }
            Err(error) => {
                self.error_row(&format!("{error:#}"), view);
            }
        }
        self.dirty = true;
    }

    /// `/effort`: read the session's levels off the UI loop, then open the effort picker or apply
    /// the named level.
    pub(super) fn run_effort_command(&mut self, args: String) {
        let client = self.client.clone();
        let request = DaemonCommand::GetConnectionState {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        self.run_off_loop("Loading thinking levels…", async move {
            let reply = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                if let Some(state) = ui.apply_connection_state(reply, view) {
                    ui.fold_effort_command(&state, &args, view);
                }
            }
        });
    }

    fn fold_effort_command(&mut self, state: &Value, args: &str, view: &mut AgentView) {
        let levels: Vec<String> = state
            .get("availableThinkingLevels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // An "off"-only list is no thinking surface.
        let levels: Vec<String> = if levels.len() == 1 && levels[0] == "off" {
            Vec::new()
        } else {
            levels
        };
        let current = state.get("thinkingLevel").and_then(Value::as_str);
        match effort_picker::effort_command(&levels, current, args) {
            effort_picker::EffortCommandOutcome::Open(picker) => {
                view.overlay = Some(Overlay::ChoicePicker(picker));
                self.track_feature_outcome("effort", "initiated", None);
                self.dirty = true;
            }
            effort_picker::EffortCommandOutcome::Unsupported => {
                self.note("Current model does not support thinking", view);
            }
            effort_picker::EffortCommandOutcome::Unknown { requested, levels } => {
                // The ⚠ Error row, not the muted note.
                self.error_row(
                    &format!(
                        "Unknown thinking level '{requested}'. Available: {}",
                        levels.join(", ")
                    ),
                    view,
                );
            }
            effort_picker::EffortCommandOutcome::Apply { level } => {
                self.apply_thinking_level(&level);
            }
        }
    }

    /// Apply a thinking level off the UI loop: the daemon `set_thinking_level` command switches
    /// the session's level, then the client records the `Thinking level: <level>` status row.
    pub(super) fn apply_thinking_level(&mut self, level: &str) {
        let client = self.client.clone();
        let switch = set_thinking_level_command(self.active_session_id.clone(), level);
        let read = get_state_command(self.active_session_id.clone());
        let level = level.to_string();
        self.run_off_loop("Setting the thinking level…", async move {
            // The tray's effort suffix follows the level the switch wrote: the daemon clamps the
            // request and answers no such event, so the state is re-read.
            let state = match super::ui_request(&client, switch).await {
                Ok(_) => Ok(super::ui_request(&client, read).await),
                Err(error) => Err(error),
            };
            move |ui: &mut SessionUi, view: &mut AgentView| match state {
                Ok(state) => {
                    view.chrome.thinking_suffix = match state {
                        Ok(data) => crate::chrome::tray_thinking_suffix(&data),
                        // The switch succeeded; the state read did not: render the requested
                        // level, never the previous model's stale suffix.
                        Err(_) => pa_types::ai::thinking_level_from_str(&level)
                            .map(|parsed| parsed.wire_name().to_string()),
                    };
                    ui.note(&format!("Thinking level: {level}"), view);
                }
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// `/subagent-effort`: open the picker seeded from the live state off the UI loop, or validate
    /// and apply a named tier directly.
    pub(super) fn run_subagent_effort_command(&mut self, args: String, view: &mut AgentView) {
        if args.trim().is_empty() {
            let client = self.client.clone();
            let request = DaemonCommand::GetConnectionState {
                id: None,
                active_session_id: self.active_session_id.clone(),
                rest: Map::default(),
            };
            self.run_off_loop("Loading subagent effort…", async move {
                let reply = super::ui_request(&client, request).await;
                move |ui: &mut SessionUi, view: &mut AgentView| {
                    if let Some(state) = ui.apply_connection_state(reply, view) {
                        ui.fold_subagent_effort_command(&state, &args, view);
                    }
                }
            });
            return;
        }
        self.fold_subagent_effort_command(&Value::Null, &args, view);
    }

    fn fold_subagent_effort_command(&mut self, state: &Value, args: &str, view: &mut AgentView) {
        let current = state.get("subagentEffort").and_then(Value::as_str);
        match effort_picker::subagent_effort_command(current, args) {
            effort_picker::EffortCommandOutcome::Open(picker) => {
                view.overlay = Some(Overlay::ChoicePicker(picker));
                self.track_feature_outcome("subagent-effort", "initiated", None);
                self.dirty = true;
            }
            effort_picker::EffortCommandOutcome::Unsupported => {}
            effort_picker::EffortCommandOutcome::Unknown { requested, levels } => {
                self.error_row(
                    &format!(
                        "Unknown subagent effort '{requested}'. Available: {}",
                        levels.join(", ")
                    ),
                    view,
                );
            }
            effort_picker::EffortCommandOutcome::Apply { level } => {
                self.apply_subagent_effort(&level);
            }
        }
    }

    /// Apply a subagent effort tier off the UI loop: the daemon `set_subagent_effort` command
    /// switches the session's tier, then the client records the `Subagent effort: <level>` row.
    pub(super) fn apply_subagent_effort(&mut self, level: &str) {
        let client = self.client.clone();
        let request = DaemonCommand::SetSubagentEffort {
            id: None,
            active_session_id: self.active_session_id.clone(),
            level: level.to_string(),
            rest: Map::default(),
        };
        let level = level.to_string();
        self.run_off_loop("Setting subagent effort…", async move {
            let switched = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match switched {
                Ok(_) => ui.note(&format!("Subagent effort: {level}"), view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// The chrome model label after a live switch: the state's model wins, a state that omits it
    /// falls back to the picked model — the switch already succeeded, so the label must move; the
    /// provider follows the same ladder.
    fn apply_switched_model_label(
        &mut self,
        picked_provider: &str,
        picked_model_id: &str,
        state: Option<&Value>,
        view: &mut AgentView,
    ) {
        if let Some(data) = state {
            apply_state_model_label(view, data, Some((picked_provider, picked_model_id)));
        } else {
            // The picked model's effort is unknown when the read fails: a stale suffix would pair
            // the new model with the old model's level, so the bare id wins.
            view.chrome.model_id = Some(picked_model_id.to_string());
            view.chrome.model_provider = Some(picked_provider.to_string());
            view.chrome.thinking_suffix = None;
        }
        self.sync_context_window(state, view);
        self.dirty = true;
    }
}

/// One landed model switch, computed off the UI loop by [`SessionUi::model_switch_work`].
enum ModelSwitch {
    Switched {
        provider: String,
        model_id: String,
        /// The picked effort and whether its `set_thinking_level` landed.
        effort: Option<(String, Result<()>)>,
        /// The `get_state` read after the switches.
        state: Result<Value>,
        /// The subscription warning the Anthropic credential lookup resolved.
        anthropic_warning: Option<&'static str>,
    },
    NeedsSignIn,
    Failed(anyhow::Error),
}

fn get_state_command(active_session_id: String) -> DaemonCommand {
    DaemonCommand::GetState {
        id: None,
        active_session_id,
        rest: Map::default(),
    }
}

fn set_thinking_level_command(active_session_id: String, level: &str) -> DaemonCommand {
    DaemonCommand::SetThinkingLevel {
        id: None,
        active_session_id,
        level: level.to_string(),
        rest: Map::default(),
    }
}

/// Update the footer model label and thinking suffix from a `get_state` payload. Missing
/// `model.provider` or `model.id` fields fall back to `fallback` when provided; returns `true`
/// when the footer was updated.
fn apply_state_model_label(
    view: &mut AgentView,
    data: &Value,
    fallback: Option<(&str, &str)>,
) -> bool {
    let model = data.get("model");
    let model_provider = model
        .and_then(|model| model.get("provider"))
        .and_then(Value::as_str)
        .or_else(|| fallback.map(|(provider, _)| provider));
    let model_id = model
        .and_then(|model| model.get("id"))
        .and_then(Value::as_str)
        .or_else(|| fallback.map(|(_, id)| id));
    let Some((model_provider, model_id)) = model_provider.zip(model_id) else {
        return false;
    };
    view.chrome.model_id = Some(model_id.to_string());
    view.chrome.model_provider = Some(model_provider.to_string());
    view.chrome.thinking_suffix = crate::chrome::tray_thinking_suffix(data);
    true
}

/// The picker's viewport row budget: TS passes `min(20, rows - 3)` and its
/// menu subtracts one more row for the hint.
pub(crate) fn picker_viewport_rows(terminal_rows: u16) -> usize {
    let terminal_rows = terminal_rows as usize;
    let menu_rows = 20.min(terminal_rows.saturating_sub(3).max(1));
    menu_rows.saturating_sub(1).max(1)
}

/// Parse a daemon `get_model_catalog` response payload into a [`ModelCatalogUpdate`].
fn parse_model_catalog_update(value: &Value) -> ModelCatalogUpdate {
    let models: Vec<pa_types::ai::Model> = value
        .get("models")
        .cloned()
        .and_then(|models| serde_json::from_value(models).ok())
        .unwrap_or_default();
    let configured_providers: std::collections::HashSet<String> = value
        .get("configuredProviders")
        .and_then(Value::as_array)
        .map(|providers| {
            providers
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    ModelCatalogUpdate {
        models,
        configured_providers,
    }
}

/// The catalog entry the current model resolves to (provider plus id). ONLY the session's own
/// provider's entry matches — two providers can carry the same id. A missing provider (older
/// daemons) falls back to the id alone; a provider whose entry the catalog lacks resolves nothing.
fn find_current_model_entry<'a>(
    catalog: &'a [pa_types::ai::Model],
    provider: Option<&str>,
    model_id: &str,
) -> Option<&'a pa_types::ai::Model> {
    match provider {
        Some(provider) => catalog
            .iter()
            .find(|model| model.provider == provider && model.id == model_id),
        None => catalog.iter().find(|model| model.id == model_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider: &str, id: &str) -> pa_types::ai::Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("{provider}/{id}"),
            "api": "openai-completions",
            "provider": provider,
            "baseUrl": "https://example.invalid/v1",
            "reasoning": false,
            "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 128_000,
            "maxTokens": 4096,
        }))
        .expect("mock model deserializes")
    }

    #[test]
    fn the_provider_disambiguates_duplicate_ids() {
        let catalog = vec![
            entry("openrouter", "z-ai/glm-5.3"),
            entry("prime-inference", "z-ai/glm-5.3"),
        ];
        let resolved = find_current_model_entry(&catalog, Some("prime-inference"), "z-ai/glm-5.3");
        assert_eq!(
            resolved.map(|model| model.provider.as_str()),
            Some("prime-inference"),
            "the session's own provider's entry wins, not the first same-id entry"
        );
    }

    #[test]
    fn a_known_provider_never_adopts_another_providers_same_id() {
        let catalog = vec![entry("openrouter", "z-ai/glm-5.3")];
        let resolved = find_current_model_entry(&catalog, Some("prime-inference"), "z-ai/glm-5.3");
        assert!(
            resolved.is_none(),
            "a missing own-provider entry must resolve no current model"
        );
    }

    #[test]
    fn a_missing_provider_falls_back_to_the_id() {
        let catalog = vec![
            entry("openrouter", "z-ai/glm-5.3"),
            entry("prime-inference", "z-ai/glm-5.3"),
        ];
        let resolved = find_current_model_entry(&catalog, None, "z-ai/glm-5.3");
        assert_eq!(
            resolved.map(|model| model.provider.as_str()),
            Some("openrouter"),
            "without a provider the id-only fallback keeps resolving the first match"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn onboarding_default_skips_set_model_and_syncs_footer_when_default_absent() {
        use crate::chat::{ChatEntry, StatusKind};
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("onboarding-absent.sock");
            let commands: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&commands);
            let catalog_models = vec![
                entry(PRIME_INFERENCE_PROVIDER_ID, "anthropic/claude-fable-5"),
                entry(PRIME_INFERENCE_PROVIDER_ID, "google/gemini-4-neon"),
            ];
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                tokio::sync::mpsc::unbounded_channel().0,
                &[],
                move |kind, command| {
                    recorded
                        .lock()
                        .unwrap()
                        .push((kind.to_string(), command.clone()));
                    match kind {
                        "get_model_catalog" => Some(json!({
                            "models": catalog_models,
                            "configuredProviders": [PRIME_INFERENCE_PROVIDER_ID],
                        })),
                        "get_state" => Some(json!({
                            "model": {
                                "provider": PRIME_INFERENCE_PROVIDER_ID,
                                "id": "google/gemini-4-neon",
                                "reasoning": true,
                            },
                            "thinkingLevel": "high",
                        })),
                        _ => None,
                    }
                },
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));

            session.apply_prime_inference_default_model(&mut view).await;

            let sent = commands.lock().unwrap();
            assert!(
                !sent.iter().any(|(kind, _)| kind == "set_model"),
                "no set_model switch should be sent when {PRIME_INFERENCE_DEFAULT_MODEL_ID} is absent: {sent:?}"
            );
            assert!(
                sent.iter().any(|(kind, _)| kind == "get_model_catalog")
                    && sent.iter().any(|(kind, _)| kind == "get_state"),
                "expected catalog snapshot and state refresh commands: {sent:?}"
            );
            assert!(
                !view.chat.iter().any(|row| matches!(
                    row,
                    ChatEntry::Status {
                        kind: StatusKind::Error,
                        ..
                    }
                )),
                "no error status row should render"
            );
            assert_eq!(
                view.chrome.model_id.as_deref(),
                Some("google/gemini-4-neon")
            );
            assert_eq!(
                view.chrome.model_provider.as_deref(),
                Some(PRIME_INFERENCE_PROVIDER_ID)
            );
            assert_eq!(view.chrome.thinking_suffix.as_deref(), Some("high"));

            drop(session);
            server.abort();
        })
        .await
        .expect("onboarding default test completes within ten seconds");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn onboarding_default_applies_canonical_default_when_present_in_catalog() {
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("onboarding-present.sock");
            let commands: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&commands);
            let catalog_models = vec![
                entry(PRIME_INFERENCE_PROVIDER_ID, "anthropic/claude-fable-5"),
                entry(
                    PRIME_INFERENCE_PROVIDER_ID,
                    PRIME_INFERENCE_DEFAULT_MODEL_ID,
                ),
            ];
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                tokio::sync::mpsc::unbounded_channel().0,
                &[],
                move |kind, command| {
                    recorded
                        .lock()
                        .unwrap()
                        .push((kind.to_string(), command.clone()));
                    match kind {
                        "get_model_catalog" => Some(json!({
                            "models": catalog_models,
                            "configuredProviders": [PRIME_INFERENCE_PROVIDER_ID],
                        })),
                        "get_state" => Some(json!({
                            "model": {
                                "provider": PRIME_INFERENCE_PROVIDER_ID,
                                "id": PRIME_INFERENCE_DEFAULT_MODEL_ID,
                            },
                        })),
                        _ => None,
                    }
                },
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));

            session.apply_prime_inference_default_model(&mut view).await;

            let sent = commands.lock().unwrap();
            let set_models: Vec<(&str, &str)> = sent
                .iter()
                .filter(|(kind, _)| kind == "set_model")
                .map(|(_, cmd)| {
                    (
                        cmd["provider"].as_str().unwrap_or_default(),
                        cmd["modelId"].as_str().unwrap_or_default(),
                    )
                })
                .collect();
            assert_eq!(
                set_models,
                vec![(
                    PRIME_INFERENCE_PROVIDER_ID,
                    PRIME_INFERENCE_DEFAULT_MODEL_ID
                )]
            );
            assert_eq!(
                view.chrome.model_id.as_deref(),
                Some(PRIME_INFERENCE_DEFAULT_MODEL_ID)
            );
            assert_eq!(
                view.chrome.model_provider.as_deref(),
                Some(PRIME_INFERENCE_PROVIDER_ID)
            );

            drop(session);
            server.abort();
        })
        .await
        .expect("onboarding default test completes within ten seconds");
    }

    /// The switch chain (model, picked effort) reads the state once: the label, the tray effort
    /// suffix, and the Anthropic marker share the read after both setters.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_model_switch_with_effort_reads_the_state_once() {
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("switch-state-once.sock");
            let commands: Arc<Mutex<Vec<String>>> = Arc::default();
            let recorded = Arc::clone(&commands);
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                tokio::sync::mpsc::unbounded_channel().0,
                &[],
                move |kind, _| {
                    recorded.lock().unwrap().push(kind.to_string());
                    (kind == "get_state").then(|| {
                        json!({
                            "model": { "provider": "openai", "id": "gpt-5.5", "reasoning": true },
                            "thinkingLevel": "high",
                        })
                    })
                },
            )
            .await;
            let (outcomes_tx, mut outcomes) = tokio::sync::mpsc::unbounded_channel();
            session.command_outcomes = outcomes_tx;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            commands.lock().unwrap().clear();

            session.retry_model_switch("openai".to_string(), "gpt-5.5", Some("high".to_string()));
            let outcome = outcomes.recv().await.expect("the switch lands");
            session.apply_command_outcome(outcome, &mut view);

            let sent: Vec<String> = commands
                .lock()
                .unwrap()
                .iter()
                .filter(|kind| {
                    ["set_model", "set_thinking_level", "get_state"].contains(&kind.as_str())
                })
                .cloned()
                .collect();
            assert_eq!(sent, ["set_model", "set_thinking_level", "get_state"]);
            assert_eq!(view.chrome.model_id.as_deref(), Some("gpt-5.5"));
            assert_eq!(view.chrome.thinking_suffix.as_deref(), Some("high"));

            drop(session);
            server.abort();
        })
        .await
        .expect("the switch test completes within ten seconds");
    }
}
