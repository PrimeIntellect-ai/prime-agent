use serde_json::Value;

use super::{AgentsViewMode, Composer, DaemonClient, UiInput};
use crate::agents_view_forest::RowKind;
use crate::editor::{Editor, EditorEvent};
use pa_types::daemon::DaemonCommand;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rename {
    pub(super) target: RenameTarget,
    pub(super) name: String,
}

pub(super) struct RenameComposer {
    pub(super) target: RenameTarget,
    pub(super) editor: Editor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RenameTarget {
    Live { active_session_id: String },
    Saved { session_path: String },
}

impl AgentsViewMode {
    pub(super) fn rename_target(&self) -> Option<(RenameTarget, String)> {
        let row = self
            .rows
            .get(self.selected)
            .filter(|row| matches!(row.kind, RowKind::Agent | RowKind::Subagent))?;
        let active = row
            .summary
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let file = row
            .summary
            .get("sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty());
        let target = match (active, file) {
            (Some(active), _) => RenameTarget::Live {
                active_session_id: active.to_string(),
            },
            (None, Some(path)) => RenameTarget::Saved {
                session_path: path.to_string(),
            },
            (None, None) => return None,
        };
        Some((
            target,
            row.summary
                .get("sessionName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ))
    }

    pub(super) fn enter_rename_mode(&mut self) {
        let Some((target, name)) = self.rename_target() else {
            if self
                .rows
                .get(self.selected)
                .is_some_and(|row| matches!(row.kind, RowKind::Agent | RowKind::Subagent))
            {
                self.set_status("This session cannot be renamed");
            }
            return;
        };
        let mut editor = Editor::new();
        editor.set_keybindings(self.keybindings.clone());
        editor.set_text(&name);
        editor.clear_autocomplete_provider();
        self.composer = Composer::Rename(Box::new(RenameComposer { target, editor }));
    }

    pub(super) fn handle_rename_key(&mut self, mut rename: Box<RenameComposer>, key: &str) {
        if self.keybindings.matches(key, "tui.select.cancel") {
            return;
        }
        rename.editor.handle_input(key);
        let submitted = rename
            .editor
            .take_events()
            .into_iter()
            .find_map(|event| match event {
                EditorEvent::Submitted(text) => Some(text),
                _ => None,
            });
        match submitted {
            Some(name) if !name.is_empty() => {
                self.set_status("Renaming agent...");
                self.pending_rename = Some(Rename {
                    target: rename.target,
                    name,
                });
            }
            Some(_) => {}
            None => self.composer = Composer::Rename(rename),
        }
    }

    pub(super) fn rename_result(&mut self, rename: Rename, outcome: Result<(), String>) {
        if let Composer::Reply(reply) = &mut self.composer {
            if reply.in_flight.is_some() {
                match &outcome {
                    Ok(()) => {
                        self.disarm_reply();
                    }
                    Err(_) => {
                        if reply.editor.get_text().is_empty() {
                            if let Some(draft) = reply.in_flight.take() {
                                reply.editor.set_text(&draft);
                            }
                        }
                    }
                }
            }
        }
        match outcome {
            Ok(()) => {
                self.set_status(&format!("Renamed to {}", rename.name));
                self.actions.push("renamed");
                if let RenameTarget::Saved { session_path } = rename.target {
                    if let Some(saved) = self.saved.iter_mut().find(|saved| {
                        saved.get("path").and_then(Value::as_str) == Some(session_path.as_str())
                    }) {
                        saved["name"] = serde_json::json!(rename.name);
                    }
                    self.rebuild_rows();
                }
            }
            Err(error) => {
                self.set_status(&format!("Failed to rename agent: {error}"));
            }
        }
    }
}

pub(super) fn spawn_rename_dispatch(
    client: &DaemonClient,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    rename: Rename,
) -> tokio::task::JoinHandle<()> {
    let client = client.clone();
    tokio::spawn(async move {
        let request = match &rename.target {
            RenameTarget::Live { active_session_id } => DaemonCommand::Rename {
                id: None,
                active_session_id: active_session_id.clone(),
                name: rename.name.clone(),
                renamed_by: None,
                rest: serde_json::Map::default(),
            },
            RenameTarget::Saved { session_path } => DaemonCommand::RenameSavedSession {
                id: None,
                active_session_id: None,
                session_path: session_path.clone(),
                name: rename.name.clone(),
                rest: serde_json::Map::default(),
            },
        };
        let outcome = match client.request(request).await {
            Ok(response) if response.success => Ok(()),
            Ok(response) => Err(response
                .error
                .unwrap_or_else(|| "the command failed".into())),
            Err(error) => Err(format!("{error:#}")),
        };
        let _ = ui_tx.send(UiInput::RenameResult { rename, outcome });
    })
}
