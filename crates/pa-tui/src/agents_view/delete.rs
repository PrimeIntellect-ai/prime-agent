use super::{
    mpsc, AgentsViewMode, AgentsViewRow, DaemonClient, DaemonCommand, RowKind, StatusTone, UiInput,
    Value,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingDelete {
    pub(super) identity: String,
    pub(super) stop: bool,
    pub(super) session_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeleteAction {
    StopSubagent {
        active_session_id: String,
        child_id: String,
        name: String,
    },
    DeleteSubagent {
        active_session_id: String,
        child_id: String,
        name: String,
    },
    StopAgent {
        active_session_id: String,
        name: String,
    },
    DeleteSavedSession {
        session_path: String,
        name: String,
    },
    StopShell {
        shell_id: String,
        name: String,
    },
}

impl DeleteAction {
    fn success_message(&self) -> String {
        match self {
            DeleteAction::StopSubagent { name, .. }
            | DeleteAction::StopAgent { name, .. }
            | DeleteAction::StopShell { name, .. } => {
                format!("Stopped {name}")
            }
            DeleteAction::DeleteSubagent { name, .. } => {
                format!("Deleted {name}")
            }
            DeleteAction::DeleteSavedSession { name, .. } => {
                format!("Deleted session {name}")
            }
        }
    }

    fn fail_word(&self) -> &'static str {
        match self {
            DeleteAction::StopSubagent { .. }
            | DeleteAction::StopAgent { .. }
            | DeleteAction::StopShell { .. } => "Stop",
            DeleteAction::DeleteSubagent { .. } | DeleteAction::DeleteSavedSession { .. } => {
                "Delete"
            }
        }
    }

    pub(super) fn effect_happened(&self, response: &pa_types::daemon::DaemonResponse) -> bool {
        let Some(data) = response.data.as_ref() else {
            return true;
        };
        match self {
            DeleteAction::StopSubagent { .. } => {
                data.get("cancelled") != Some(&serde_json::json!(false))
            }
            DeleteAction::DeleteSubagent { .. } => {
                data.get("deleted") != Some(&serde_json::json!(false))
            }
            DeleteAction::StopAgent { .. } | DeleteAction::StopShell { .. } => true,
            DeleteAction::DeleteSavedSession { .. } => {
                data.get("ok").map(serde_json::Value::as_bool) != Some(Some(false))
            }
        }
    }
}

pub(super) fn no_effect_summary(data: Option<&serde_json::Value>) -> String {
    data.and_then(|data| {
        data.get("error")
            .or_else(|| data.get("reason"))
            .or_else(|| data.get("ok"))
            .or(Some(data))
    })
    .map_or_else(
        || "nothing changed".to_string(),
        |value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string)
        },
    )
}

pub(crate) async fn execute_delete_action(
    client: &DaemonClient,
    action: &DeleteAction,
) -> (String, StatusTone) {
    let request = match action {
        DeleteAction::StopSubagent {
            active_session_id,
            child_id,
            ..
        } => DaemonCommand::CancelRlmChild {
            id: None,
            active_session_id: active_session_id.clone(),
            child_id: child_id.clone(),
            rest: serde_json::Map::default(),
        },
        DeleteAction::DeleteSubagent {
            active_session_id,
            child_id,
            ..
        } => DaemonCommand::DeleteRlmSubagent {
            id: None,
            active_session_id: active_session_id.clone(),
            child_id: child_id.clone(),
            rest: serde_json::Map::default(),
        },
        DeleteAction::StopAgent {
            active_session_id, ..
        } => DaemonCommand::Kill {
            id: None,
            active_session_id: active_session_id.clone(),
            rest: serde_json::Map::default(),
        },
        DeleteAction::DeleteSavedSession { session_path, .. } => {
            DaemonCommand::DeleteSavedSession {
                id: None,
                active_session_id: None,
                session_path: session_path.clone(),
                rest: serde_json::Map::default(),
            }
        }
        DeleteAction::StopShell { shell_id, .. } => DaemonCommand::KillPersistentShell {
            id: None,
            shell_id: shell_id.clone(),
            rest: serde_json::Map::default(),
        },
    };
    match client.request(request).await {
        Ok(response) if response.success && action.effect_happened(&response) => {
            (action.success_message(), StatusTone::Muted)
        }
        Ok(response) if response.success => {
            let summary = no_effect_summary(response.data.as_ref());
            (
                format!("{} did not change anything: {summary}", action.fail_word()),
                StatusTone::Warning,
            )
        }
        Ok(response) => {
            let error = response
                .error
                .unwrap_or_else(|| "the command failed".into());
            (
                format!("{} failed: {error}", action.fail_word()),
                StatusTone::Error,
            )
        }
        Err(error) => (
            format!("{} failed: {error}", action.fail_word()),
            StatusTone::Error,
        ),
    }
}

pub(super) fn spawn_delete_dispatch(
    client: &DaemonClient,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    action: DeleteAction,
) -> tokio::task::JoinHandle<()> {
    let client = client.clone();
    tokio::spawn(async move {
        let (outcome, tone) = execute_delete_action(&client, &action).await;
        let deleted_saved_path = match &action {
            DeleteAction::DeleteSavedSession { session_path, .. }
                if outcome.starts_with("Deleted session") =>
            {
                Some(session_path.clone())
            }
            DeleteAction::DeleteSavedSession { .. }
            | DeleteAction::StopSubagent { .. }
            | DeleteAction::DeleteSubagent { .. }
            | DeleteAction::StopAgent { .. }
            | DeleteAction::StopShell { .. } => None,
        };
        let _ = ui_tx.send(UiInput::DeleteResult {
            message: outcome,
            tone,
            deleted_saved_path,
        });
    })
}

impl AgentsViewMode {
    pub(super) fn confirm_delete_for_selected(&mut self, was_armed: Option<PendingDelete>) {
        let executes = was_armed.is_some_and(|pending| {
            self.rows.get(self.selected).is_some_and(|row| {
                row.identity == pending.identity && Self::delete_arm_word(row) == pending.stop
            })
        });
        if executes {
            if let Some(action) = self.delete_action_for_selected() {
                self.pending_delete_action = Some(action);
            }
        } else if let Some(pending) = self.delete_arm_target() {
            self.pending_delete = Some(pending);
        }
    }

    pub(super) fn delete_arm_target(&self) -> Option<PendingDelete> {
        let row = self.rows.get(self.selected)?;
        let stop = Self::delete_arm_word(row);
        match row.kind {
            RowKind::SubagentSummary | RowKind::Code | RowKind::Shells | RowKind::FactoryRuns => {
                None
            }
            RowKind::PersistentShell => Some(()),
            RowKind::Agent if row.summary.get("activeSessionId").is_some() => row
                .summary
                .get("activeSessionId")
                .map(Value::as_str)
                .map(|_| ()),
            RowKind::Agent if row.summary.get("rlmChildId").is_some() => {
                row.summary.get("rlmChildId").map(Value::as_str).map(|_| ())
            }
            RowKind::Agent => row
                .summary
                .get("sessionFile")
                .map(Value::as_str)
                .map(|_| ()),
            RowKind::Subagent => row.summary.get("rlmChildId").map(Value::as_str).map(|_| ()),
        }?;
        let parent_session_missing = !row
            .summary
            .get("parentActiveSessionId")
            .is_some_and(Value::is_string)
            && row
                .parent_identity
                .as_deref()
                .and_then(|identity| self.rows.iter().find(|row| row.identity == identity))
                .and_then(|parent| {
                    parent
                        .summary
                        .get("activeSessionId")
                        .and_then(Value::as_str)
                })
                .is_none();
        if (row.kind == RowKind::Subagent || row.summary.get("rlmChildId").is_some())
            && parent_session_missing
        {
            return None;
        }
        Some(PendingDelete {
            identity: row.identity.clone(),
            stop,
            session_key: self.armed_session_key(row),
        })
    }

    fn child_parent_session_key(&self, row: &AgentsViewRow) -> Option<String> {
        if let Some(parent_id) = row
            .summary
            .get("parentActiveSessionId")
            .and_then(Value::as_str)
        {
            return Some(parent_id.to_string());
        }
        row.parent_identity
            .as_deref()
            .and_then(|identity| self.rows.iter().find(|row| row.identity == identity))
            .and_then(|parent| {
                parent
                    .summary
                    .get("activeSessionId")
                    .and_then(Value::as_str)
            })
            .map(str::to_string)
    }

    pub(super) fn armed_session_key(&self, row: &AgentsViewRow) -> Option<String> {
        if row.kind == RowKind::Subagent || row.summary.get("rlmChildId").is_some() {
            return self.child_parent_session_key(row);
        }
        row.summary
            .get("activeSessionId")
            .or_else(|| row.summary.get("sessionFile"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    pub(super) fn delete_arm_word(row: &AgentsViewRow) -> bool {
        if row.kind == RowKind::PersistentShell {
            true
        } else if row.summary.get("rlmChildId").is_some() {
            row.section == crate::agents_view_state::Section::Running
        } else {
            row.summary.get("activeSessionId").is_some()
        }
    }

    pub(super) fn delete_action_for_selected(&self) -> Option<DeleteAction> {
        let row = self.rows.get(self.selected)?;
        let name = row.title.clone();
        let child_id = row
            .summary
            .get("rlmChildId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let active_session_id = row
            .summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(child_id) = child_id {
            if matches!(
                row.kind,
                RowKind::SubagentSummary | RowKind::Shells | RowKind::FactoryRuns
            ) {
                return None;
            }
            let active_session_id = self.child_parent_session_key(row)?;
            if Self::delete_arm_word(row) {
                return Some(DeleteAction::StopSubagent {
                    active_session_id,
                    child_id,
                    name,
                });
            }
            return Some(DeleteAction::DeleteSubagent {
                active_session_id,
                child_id,
                name,
            });
        }
        match row.kind {
            RowKind::SubagentSummary
            | RowKind::Subagent
            | RowKind::Code
            | RowKind::Shells
            | RowKind::FactoryRuns => None,
            RowKind::PersistentShell => {
                let shell_id = row.summary.get("shellId")?.as_str()?.to_string();
                Some(DeleteAction::StopShell { shell_id, name })
            }
            RowKind::Agent => {
                if let Some(active_session_id) = active_session_id {
                    Some(DeleteAction::StopAgent {
                        active_session_id,
                        name,
                    })
                } else {
                    let session_path = row.summary.get("sessionFile")?.as_str()?.to_string();
                    Some(DeleteAction::DeleteSavedSession { session_path, name })
                }
            }
        }
    }

    pub(super) fn take_delete_action(&mut self) -> Option<DeleteAction> {
        self.pending_delete_action.take()
    }

    pub(super) fn delete_result(
        &mut self,
        message: &str,
        tone: StatusTone,
        deleted_saved_path: Option<String>,
    ) {
        self.set_status_tone(message, tone);
        if let Some(path) = deleted_saved_path {
            self.deleted_saved_paths.insert(path.clone());
            self.saved.retain(|saved| {
                saved
                    .get("path")
                    .and_then(Value::as_str)
                    .is_none_or(|saved_path| saved_path != path)
            });
            self.rebuild_rows();
        }
    }
}
