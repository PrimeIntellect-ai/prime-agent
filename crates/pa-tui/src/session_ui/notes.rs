//! The note/toast/error-row rendering family, the tray rebuild, the
//! goal-tray glue, and the anthropic-subscription warning pair that
//! rides it.
use super::{
    format_goal_status, terminal_columns, AgentView, ChatEntry, DaemonCommand, Duration, Map,
    Overlay, SessionUi, StatusKind, Value, ANTHROPIC_SUBSCRIPTION_AUTH_WARNING,
    UI_REQUEST_TIMEOUT_MS,
};

impl SessionUi {
    /// One `goal_update` session event: store the state, announce as a status
    /// row when the dedupe rules say so, and sync the tray goal label.
    pub(super) fn apply_goal_update(&mut self, goal: Value, view: &mut AgentView) {
        let Ok(goal) = serde_json::from_value::<pa_types::goal::GoalState>(goal) else {
            return;
        };
        let announce = self.goal_view.apply_update(goal.clone());
        if announce {
            self.announce_goal_status(view);
        }
        if let Some(Overlay::Goal(panel)) = view.overlay.as_mut() {
            panel.goal = goal;
        }
        self.sync_goal_tray(view);
    }

    fn announce_goal_status(&mut self, view: &mut AgentView) {
        let columns = terminal_columns();
        let text = format_goal_status(&self.goal_view.goal, columns);
        let updated_in_place = match self.goal_view.last_status_index {
            Some(index) if index + 1 == view.chat_len() => {
                view.update_status_row(index, &text, StatusKind::Info)
            }
            _ => false,
        };
        if !updated_in_place {
            view.push_entry(ChatEntry::Status {
                text,
                kind: StatusKind::Info,
            });
            self.goal_view.last_status_index = Some(view.chat_len() - 1);
        }
        self.dirty = true;
    }

    pub(crate) fn sync_goal_tray(&mut self, view: &mut AgentView) {
        let previous = view.chrome.activity.clone();
        self.update_subagent_summary(view);
        if previous != view.chrome.activity {
            self.dirty = true;
        }
    }

    pub(crate) fn rebuild_tray(&mut self, view: &mut AgentView) {
        view.chrome.context = self.context;
        view.chrome.chat_name = self.session_display();
        self.dirty = true;
    }

    pub(crate) fn note(&mut self, text: &str, view: &mut AgentView) {
        self.note_as(text, StatusKind::Info, view);
    }

    pub(crate) fn toast(&mut self, text: &str, view: &mut AgentView) {
        view.toasts.push(text);
        self.dirty = true;
    }

    pub(crate) fn plain_row(&mut self, text: &str, view: &mut AgentView) {
        view.push_entry(ChatEntry::Status {
            text: text.to_string(),
            kind: StatusKind::Info,
        });
        self.last_status_index = None;
        self.dirty = true;
    }

    pub(crate) fn note_as(&mut self, text: &str, kind: StatusKind, view: &mut AgentView) {
        let updated_in_place = match self.last_status_index {
            Some(index) if index + 1 == view.chat_len() => {
                view.update_status_row(index, text, kind.clone())
            }
            _ => false,
        };
        if !updated_in_place {
            view.push_entry(ChatEntry::Status {
                text: text.to_string(),
                kind,
            });
            self.last_status_index = Some(view.chat_len() - 1);
        }
        self.dirty = true;
    }

    pub(crate) fn maybe_warn_anthropic_subscription_auth(
        &mut self,
        provider: &str,
        view: &mut AgentView,
    ) {
        if provider != crate::provider_auth::ANTHROPIC_PROVIDER_ID
            || !self
                .client_settings
                .as_ref()
                .is_none_or(|settings| settings.warnings_anthropic_extra_usage())
        {
            return;
        }
        self.anthropic_subscription_warning_shown = true;
        self.mark_anthropic_warning_shown();
        view.push_entry(ChatEntry::Status {
            text: format!("\u{26a0} {ANTHROPIC_SUBSCRIPTION_AUTH_WARNING}"),
            kind: StatusKind::Warning,
        });
        self.last_status_index = None;
        self.dirty = true;
    }

    pub(crate) fn maybe_show_telemetry_notice(&mut self, view: &mut AgentView) {
        let Some(settings) = self.client_settings.clone() else {
            return;
        };
        if !settings.telemetry_notice_due() {
            return;
        }
        view.push_entry(ChatEntry::Status {
            text: "Prime Agent sends pseudonymous usage and performance metrics without prompts, responses, tool content, file paths, or repository data. Disable this with /telemetry off, telemetry.enabled=false, PRIME_AGENT_TELEMETRY=0, DO_NOT_TRACK=1, or offline mode."
                .to_string(),
            kind: StatusKind::Info,
        });
        let _ = settings.set_telemetry_notice_shown();
        self.dirty = true;
    }

    pub(crate) async fn maybe_warn_anthropic_subscription_auth_if_subscribed(
        &mut self,
        provider: Option<&str>,
        view: &mut AgentView,
    ) {
        if self.anthropic_subscription_warning_shown {
            return;
        }
        let warnings_enabled = self
            .client_settings
            .as_ref()
            .is_none_or(|settings| settings.warnings_anthropic_extra_usage());
        if !warnings_enabled || provider != Some("anthropic") {
            return;
        }
        let Some(auth) = self.provider_auth.clone() else {
            return;
        };
        if let Some(warning) = auth.0.anthropic_subscription_warning().await {
            if self.anthropic_warning_already_shown().await {
                self.anthropic_subscription_warning_shown = true;
                return;
            }
            self.anthropic_subscription_warning_shown = true;
            self.mark_anthropic_warning_shown();
            view.push_entry(ChatEntry::Status {
                text: format!("\u{26a0} {warning}"),
                kind: StatusKind::Warning,
            });
            self.last_status_index = None;
            self.dirty = true;
        }
    }

    async fn anthropic_warning_already_shown(&mut self) -> bool {
        self.bounded_request(
            Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
            DaemonCommand::GetState {
                id: None,
                active_session_id: self.active_session_id.clone(),
                rest: Map::default(),
            },
        )
        .await
        .ok()
        .and_then(|state| {
            state
                .get("anthropicWarningShown")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
    }

    fn mark_anthropic_warning_shown(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let pending = self.anthropic_warning_mark_pending.clone();
        pending.store(true, std::sync::atomic::Ordering::Release);
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                client.request_ok(DaemonCommand::MarkAnthropicWarningShown {
                    id: None,
                    active_session_id,
                    rest: Map::default(),
                }),
            )
            .await;
            pending.store(false, std::sync::atomic::Ordering::Release);
        });
    }

    pub(crate) fn anthropic_warning_mark_pending(&self) -> bool {
        self.anthropic_warning_mark_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn error_row(&mut self, message: &str, view: &mut AgentView) {
        view.push_entry(ChatEntry::Status {
            text: format!("\u{26a0} Error: {message}"),
            kind: StatusKind::Error,
        });
        self.dirty = true;
    }
}
