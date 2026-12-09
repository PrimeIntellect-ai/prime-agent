//! The provider login/logout selectors and the inline auth panel, the
//! parked model sign-in, and the `/mcp` auth flow.
use super::{
    key_event_to_id, picker_viewport_rows, AgentView, AuthSelectorAction, AuthSelectorKind,
    DaemonCommand, Duration, KeyEvent, Map, ModelSelectionApplied, Overlay, Result, SessionUi,
    UI_REQUEST_TIMEOUT_MS,
};

/// The outcome of one daemon `set_model` attempt: the switch landed, the provider is not signed in
/// (the sign-in flow owns the retry), or the switch failed (error row already rendered).
#[derive(Debug)]
pub(super) enum SetModelOutcome {
    Switched,
    NeedsSignIn,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingModelSignIn {
    provider: String,
    model_id: String,
    effort: Option<String>,
}

impl SessionUi {
    pub(crate) async fn open_provider_auth(
        &mut self,
        kind: AuthSelectorKind,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(auth) = self.provider_auth.clone() else {
            let command = if kind == AuthSelectorKind::Login {
                "/login"
            } else {
                "/logout"
            };
            self.note(
                &format!("{command} is not available in this client yet"),
                view,
            );
            return Ok(());
        };
        let rows = match kind {
            AuthSelectorKind::Login => auth.0.login_options().await,
            AuthSelectorKind::Logout => auth.0.logout_options().await,
        };
        if kind == AuthSelectorKind::Logout && rows.is_empty() {
            self.note(
                "No stored credentials to remove. /logout only removes credentials saved by /login; environment variables and models.json config are unchanged.",
                view,
            );
            return Ok(());
        }
        view.editor.set_text("");
        view.overlay = Some(Overlay::ProviderAuth(
            crate::provider_auth::ProviderAuthSelector::new(kind, rows),
        ));
        self.dirty = true;
        Ok(())
    }

    pub(crate) async fn handle_provider_auth_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = {
            let Some(Overlay::ProviderAuth(selector)) = view.overlay.as_mut() else {
                return Ok(());
            };
            let kb = view.editor.keybindings();
            selector.handle_key(&id, kb)
        };
        match action {
            AuthSelectorAction::None => {}
            AuthSelectorAction::Cancel => {
                view.overlay = None;

                self.pending_model_sign_in = None;
            }
            AuthSelectorAction::LoginError { message } => {
                view.overlay = None;

                self.pending_model_sign_in = None;
                self.error_row(&message, view);
            }
            AuthSelectorAction::Login { provider, api_key } => {
                view.overlay = None;
                if let Some(api_key) = api_key {
                    let auth = self.provider_auth.clone().expect("the selector was open");
                    let outcome = auth.0.login(&provider, Some(&api_key)).await;
                    self.apply_auth_outcome(outcome, &provider.id, view).await;
                    self.maybe_warn_anthropic_subscription_auth_if_subscribed(
                        Some(provider.id.as_str()),
                        view,
                    )
                    .await;
                } else {
                    let auth = self.provider_auth.clone().expect("the selector was open");
                    if provider.id.starts_with("mcp:")
                        || provider.id == crate::provider_auth::PRIME_INFERENCE_PROVIDER_ID
                        || crate::provider_auth::SUBSCRIPTION_PROVIDER_IDS
                            .contains(&provider.id.as_str())
                    {
                        self.start_provider_panel_login(&provider, auth, view);
                    } else {
                        let outcome = auth.0.login(&provider, None).await;
                        self.apply_auth_outcome(outcome, &provider.id, view).await;
                    }
                }
            }
            AuthSelectorAction::Logout { provider } => {
                view.overlay = None;
                let auth = self.provider_auth.clone().expect("the selector was open");
                let outcome = auth.0.logout(&provider).await;
                self.apply_auth_outcome(outcome, &provider.id, view).await;
            }
        }
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn auth_panel_handle(&self) -> crate::auth_panel::AuthPanelHandle {
        crate::auth_panel::AuthPanelHandle::new(self.auth_panel_notes.clone())
    }

    fn start_provider_panel_login(
        &mut self,
        provider: &crate::provider_auth::ProviderRow,
        auth: crate::provider_auth::ProviderAuthCommandsHandle,
        view: &mut AgentView,
    ) {
        let panel = crate::auth_panel::AuthPanelHandle::new(self.auth_panel_notes.clone());
        let mut session_dialog =
            crate::auth_panel::AuthPanel::new(format!("Login to {}", provider.name));
        session_dialog.set_cancel_signal(panel.cancel_signal());
        view.overlay = Some(Overlay::AuthPanel(session_dialog));
        if let Some(previous) = self.auth_panel_cancel.take() {
            previous.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.auth_panel_cancel = crate::provider_auth::SUBSCRIPTION_PROVIDER_IDS
            .contains(&provider.id.as_str())
            .then(|| panel.cancel_flag());
        let provider = provider.clone();
        tokio::spawn(async move {
            let outcome = auth.0.login_on_panel(&provider, panel.clone()).await;
            if !panel.cancelled() {
                panel.send(crate::auth_panel::AuthPanelRequest::ProviderSettled {
                    provider: provider.id.clone(),
                    outcome,
                });
            }
        });
    }

    pub(crate) fn handle_auth_panel_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let kb = view.editor.keybindings();
        if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
            panel.handle_key(&id, kb, &mut self.osc_sink);
        }
        let cancel_key = kb.matches(&id, "tui.select.cancel");
        let team_picker = matches!(
            &view.overlay,
            Some(Overlay::AuthPanel(panel)) if panel.team_picker_mounted()
        );
        if cancel_key && !team_picker {
            if let Some(cancel) = self.auth_panel_cancel.take() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            view.overlay = None;
        }
        self.dirty = true;
        Ok(())
    }

    pub(crate) async fn apply_auth_outcome(
        &mut self,
        outcome: crate::provider_auth::ProviderAuthOutcome,
        provider: &str,
        view: &mut AgentView,
    ) {
        let parked = self
            .pending_model_sign_in
            .take()
            .filter(|pending| pending.provider == provider);
        match outcome {
            crate::provider_auth::ProviderAuthOutcome::Status(message) => {
                self.note(&message, view);
                if let Some(pending) = parked {
                    self.finish_model_sign_in(pending, view).await;
                }
                // A landed login or logout may change the auth scope the daemon's catalog refreshes
                // under: re-fetch now so the next open serves the new account's view.
                self.spawn_model_catalog_refresh();
            }
            crate::provider_auth::ProviderAuthOutcome::Error(message) => {
                self.error_row(&message, view);
            }
            // A cancelled flow stays silent.
            crate::provider_auth::ProviderAuthOutcome::Cancelled => {}
        }
    }

    pub(crate) async fn apply_auth_panel_request(
        &mut self,
        request: crate::auth_panel::AuthPanelRequest,
        view: &mut AgentView,
    ) {
        use crate::auth_panel::AuthPanelRequest;
        match request {
            AuthPanelRequest::Progress { message, .. } => {
                if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
                    panel.push_progress(&message);
                }
            }
            AuthPanelRequest::Waiting { message } => {
                if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
                    panel.push_waiting(&message);
                }
            }
            AuthPanelRequest::AuthUrl { url, instructions } => {
                if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
                    panel.show_auth_url(url, instructions);
                }
            }
            AuthPanelRequest::PastePrompt {
                prompt,
                tone,
                style,
                allow_empty,
                reply,
            } => {
                if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
                    panel.mount_paste(&prompt, tone, style, allow_empty, reply);
                }
            }
            AuthPanelRequest::SelectTeam {
                teams,
                current,
                reply,
            } => {
                if let Some(Overlay::AuthPanel(panel)) = view.overlay.as_mut() {
                    panel.mount_teams(teams, current, reply);
                }
            }
            AuthPanelRequest::ProviderSettled { provider, outcome } => {
                self.auth_panel_cancel = None;
                view.close_overlay_if(|overlay| matches!(overlay, Overlay::AuthPanel(_)));
                let completed = matches!(
                    outcome,
                    crate::provider_auth::ProviderAuthOutcome::Status(_)
                );
                self.apply_auth_outcome(outcome, &provider, view).await;
                if completed {
                    self.maybe_warn_anthropic_subscription_auth(&provider, view);
                }
            }
            AuthPanelRequest::McpSettled { note } => {
                view.close_overlay_if(|overlay| matches!(overlay, Overlay::AuthPanel(_)));
                self.note(&note, view);
            }
            AuthPanelRequest::TracesSettled { outcome, gen } => {
                if gen == self.traces_login_gen {
                    view.close_overlay_if(|overlay| matches!(overlay, Overlay::AuthPanel(_)));
                    self.finish_traces_login(outcome, view).await;
                }
            }
        }
        self.dirty = true;
    }

    pub(crate) async fn handle_mcp_command(
        &mut self,
        resolved: &pa_types::slash_commands::ResolvedSlashCommand,
        view: &mut AgentView,
    ) -> Result<()> {
        if !resolved.args.trim().is_empty() {
            view.editor
                .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
            self.error_row("Usage: /mcp (Tab filters the menu)", view);
            return Ok(());
        }
        self.open_mcp_view("/mcp", view, "").await?;
        self.track_menu_opened("mcp", "command");
        Ok(())
    }

    pub(crate) fn run_mcp_auth(&mut self, view: &mut AgentView) {
        let Some(intent) = self.pending_mcp_auth.take() else {
            return;
        };
        let Some(auth) = self.client_auth.clone() else {
            self.note("/mcp is not available in this client yet", view);
            return;
        };
        let panel = crate::auth_panel::AuthPanelHandle::new(self.auth_panel_notes.clone());
        let mut mcp_dialog = crate::auth_panel::AuthPanel::new(intent.title);
        mcp_dialog.set_cancel_signal(panel.cancel_signal());
        view.overlay = Some(Overlay::AuthPanel(mcp_dialog));
        let args = intent.args;
        tokio::spawn(async move {
            let note =
                crate::client_auth::run_mcp_auth_command(auth.0.as_ref(), &args, panel.clone())
                    .await;
            panel.send(crate::auth_panel::AuthPanelRequest::McpSettled { note });
        });
    }

    pub(crate) async fn open_mcp_view(
        &mut self,
        command: &str,
        view: &mut AgentView,
        search: &str,
    ) -> Result<()> {
        let data = match self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::GetMcpConnections {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await
        {
            Ok(data) => data,
            Err(error) => {
                self.note(&format!("{command} failed: {error:#}"), view);
                return Ok(());
            }
        };
        let mut mcp_view = crate::mcp_view::McpView::from_response(
            &data,
            picker_viewport_rows(view.terminal_rows()),
        );
        if !search.trim().is_empty() {
            mcp_view.set_search(search);
        }
        view.overlay = Some(Overlay::Mcp(mcp_view));
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn handle_mcp_view_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::Mcp(mcp_view)) => {
                Some(mcp_view.handle_key(&id, view.editor.keybindings()))
            }
            _ => None,
        };
        match action {
            Some(crate::mcp_view::McpViewAction::None) | None => {}
            Some(crate::mcp_view::McpViewAction::Cancel) => {
                view.overlay = None;
                self.picker_restored_draft = false;
                self.dirty = true;
            }
            Some(crate::mcp_view::McpViewAction::Select { server, label }) => {
                view.overlay = None;
                self.dirty = true;
                // The Tab path's typed partial is fulfilled by the resolution; the
                // browse-restore path holds the user's draft instead.
                if self.picker_restored_draft {
                    self.picker_restored_draft = false;
                } else {
                    view.editor.set_text("");
                }
                // Enter runs the connection's login flow through the internal auth seam
                // without submitting a typed slash-command argument.
                self.pending_mcp_auth = Some(McpAuthIntent {
                    args: format!("login {server}"),
                    title: format!("Login to {label}"),
                });
            }
            Some(crate::mcp_view::McpViewAction::Paste { server, label }) => {
                view.overlay = None;
                self.dirty = true;
                if self.picker_restored_draft {
                    self.picker_restored_draft = false;
                } else {
                    view.editor.set_text("");
                }
                self.pending_mcp_auth = Some(McpAuthIntent {
                    args: format!("paste {server}"),
                    title: format!("Connect {label}"),
                });
            }
            Some(crate::mcp_view::McpViewAction::Key { id, label }) => {
                view.overlay = None;
                self.dirty = true;
                if self.picker_restored_draft {
                    self.picker_restored_draft = false;
                } else {
                    view.editor.set_text("");
                }
                self.pending_mcp_auth = Some(McpAuthIntent {
                    args: format!("key {id}"),
                    title: format!("Connect {label}"),
                });
            }
        }
        Ok(())
    }

    pub(crate) async fn begin_model_sign_in(
        &mut self,
        applied: &ModelSelectionApplied,
        view: &mut AgentView,
    ) {
        let provider = &applied.provider;
        let model_id = &applied.model_id;
        let Some(auth) = self.provider_auth.clone() else {
            self.error_row(
                &format!("Authentication for {provider} must be configured externally."),
                view,
            );
            return;
        };
        let rows = auth.0.login_options().await;
        if !rows.iter().any(|row| row.id == applied.provider) {
            self.error_row(
                &format!("Authentication for {provider} must be configured externally."),
                view,
            );
            return;
        }
        self.pending_model_sign_in = Some(PendingModelSignIn {
            provider: provider.clone(),
            model_id: model_id.clone(),
            effort: applied.effort.clone(),
        });
        self.note(
            &format!("Sign in to {provider} to use {provider}/{model_id}"),
            view,
        );
        let mut selector =
            crate::provider_auth::ProviderAuthSelector::new(AuthSelectorKind::Login, rows);
        selector.preselect_provider(provider);
        view.overlay = Some(Overlay::ProviderAuth(selector));
        self.dirty = true;
    }

    async fn finish_model_sign_in(&mut self, pending: PendingModelSignIn, view: &mut AgentView) {
        let PendingModelSignIn {
            provider,
            model_id,
            effort,
        } = pending;
        self.spawn_model_catalog_refresh();
        match self.try_set_model(&provider, &model_id, view).await {
            SetModelOutcome::Switched => {
                if let Some(level) = &effort {
                    self.apply_thinking_level(level, view).await;
                }
            }
            SetModelOutcome::NeedsSignIn => {
                self.error_row(
                    &format!("Authentication completed, but {provider} is still unavailable."),
                    view,
                );
            }
            SetModelOutcome::Failed => {}
        }
    }
}

pub(crate) struct McpAuthIntent {
    pub(crate) args: String,
    pub(crate) title: String,
}
