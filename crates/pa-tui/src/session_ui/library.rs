use std::time::Duration;

use anyhow::Result;
use serde_json::{Map, Value};

use pa_types::daemon::DaemonCommand;

use super::{AgentView, Overlay};

use crate::factory_view::{
    overview_reply_lists_runs, parse_library_machines, parse_library_warnings, parse_overview_runs,
    parse_overview_warnings, FactoryRow, LibraryRun, LibraryView, LibraryViewAction,
    MALFORMED_LIBRARY_REPLY_ERROR, MALFORMED_OVERVIEW_REPLY_ERROR,
};
use crate::session_ui::{picker_viewport_rows, UI_REQUEST_TIMEOUT_MS};

pub(crate) enum LibraryUpdate {
    Machines {
        session: String,
        epoch: u64,
        data: Value,
    },
    Error {
        session: String,
        epoch: u64,
        message: String,
    },
    Overview {
        session: String,
        epoch: u64,
        data: Value,
    },
    OverviewError {
        session: String,
        epoch: u64,
        message: String,
    },
    /// One machine's drill-in graph (or the error that replaced it).
    Detail {
        session: String,
        epoch: u64,
        name: String,
        result: Result<Value, String>,
    },
}

impl super::SessionUi {
    pub(crate) fn open_factory_page(&mut self, view: &mut AgentView, user_initiated: bool) {
        if !self.factory_activity_supported() {
            self.note(
                "The machines page needs a daemon that advertises the factory lane (turn it on with /factory on)",
                view,
            );
            return;
        }
        if user_initiated {
            self.track_feature_outcome("factory", "initiated", None);
        }
        self.library_list_epoch += 1;
        // A drill-in fetched for an earlier open never lands on this one.
        self.library_detail_epoch += 1;
        let rows = usize::from(view.terminal_rows())
            .saturating_sub(1)
            .max(picker_viewport_rows(view.terminal_rows()));
        let mut own_owner_ids = vec![self.session_id.clone()];
        if self.active_session_id != self.session_id {
            own_owner_ids.push(self.active_session_id.clone());
        }
        let mut runs: Vec<LibraryRun> = parse_overview_runs(&self.factory_overview)
            .into_iter()
            .map(|mut run| {
                run.saved = true;
                run
            })
            .collect();
        self.append_uncarried_scoped_rows(&mut runs);
        view.overlay = Some(Overlay::Library(LibraryView::new(
            runs,
            own_owner_ids,
            rows,
        )));
        self.dirty = true;
        self.spawn_library_list_refresh();
        self.spawn_library_overview_refresh();
        self.spawn_factory_refresh();
    }

    /// One key press while the view is open: the view resolves the key;
    /// the drill-in's fetch runs off the key loop (its reply or error lands
    /// through the library channel), and Esc closes.
    pub(crate) fn handle_library_view_key(
        &mut self,
        key: crossterm::event::KeyEvent,
        view: &mut AgentView,
    ) {
        let Some(id) = super::key_event_to_id(&key) else {
            return;
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::Library(page)) => Some(page.handle_key(&id, view.editor.keybindings())),
            _ => None,
        };
        match action {
            Some(LibraryViewAction::None) | None => {}
            Some(LibraryViewAction::Close) => {
                view.overlay = None;
                self.close_panel_to_agents_view();
                self.dirty = true;
            }
            Some(LibraryViewAction::DrillIn { name }) => {
                self.spawn_library_graph_fetch(view, name);
            }
            Some(LibraryViewAction::OpenRun { run_id }) => {
                self.open_factory_runs(view, Some(FactoryRow::header(&run_id)));
            }
            Some(LibraryViewAction::SavedRun {
                run_id,
                rearm_pending,
            }) => {
                let backing = if rearm_pending {
                    "waiting for its kernel to re-arm it"
                } else {
                    "no live read backs it"
                };
                if let Some(library_view) = view.machines_page_mut() {
                    library_view.set_row_notice(Some(format!(
                        "run {run_id} is saved — {backing}; a paused run resumes only through an explicit resume"
                    )));
                }
                self.dirty = true;
            }
            Some(LibraryViewAction::ForeignRun { owner }) => {
                if let Some(library_view) = view.machines_page_mut() {
                    library_view.set_row_notice(Some(format!(
                        "run belongs to session {owner} — open that session to stop or resume it"
                    )));
                }
                self.dirty = true;
            }
        }
    }

    /// Fetch one machine's graph payload over the lane (the drill-in) off
    /// the key loop: the read may boot the session's kernel, which can
    /// outlast the UI request bound, so it takes the long-running class and
    /// its reply lands through the library channel. A later drill-in's
    /// epoch drops an older reply.
    fn spawn_library_graph_fetch(&mut self, view: &mut AgentView, name: String) {
        self.library_detail_epoch += 1;
        let epoch = self.library_detail_epoch;
        if let Some(library_view) = view.machines_page_mut() {
            library_view.set_row_notice(Some(format!("opening machine {name}…")));
        }
        self.dirty = true;
        let client = self.client.clone();
        let session = self.active_session_id.clone();
        let tx = self.library_updates.clone();
        tokio::spawn(async move {
            let fetched = client
                .request_ok_with_timeout(
                    DaemonCommand::FactoryActivity {
                        id: None,
                        active_session_id: session.clone(),
                        action: "library".to_string(),
                        run_id: None,
                        spec_id: Some(name.clone()),
                        timeout_ms: None,
                        rest: Map::default(),
                    },
                    crate::daemon_client::LONG_RUNNING_REQUEST_TIMEOUT_MS,
                )
                .await;
            let _ = tx.send(LibraryUpdate::Detail {
                session,
                epoch,
                name,
                result: fetched.map_err(|error| format!("{error:#}")),
            });
        });
    }

    pub(crate) fn spawn_library_list_refresh(&mut self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let epoch = self.library_list_epoch;
        let tx = self.library_updates.clone();
        tokio::spawn(async move {
            // The daemon answers the list from its own library scan: no kernel.
            let fetched = tokio::time::timeout(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                client.request_ok(DaemonCommand::FactoryActivity {
                    id: None,
                    active_session_id: active_session_id.clone(),
                    action: "library".to_string(),
                    run_id: None,
                    spec_id: None,
                    timeout_ms: None,
                    rest: Map::default(),
                }),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the machine list request timed out")));
            let update = match fetched {
                Ok(data) => LibraryUpdate::Machines {
                    session: active_session_id,
                    epoch,
                    data,
                },
                Err(error) => LibraryUpdate::Error {
                    session: active_session_id,
                    epoch,
                    message: format!("{error:#}"),
                },
            };
            let _ = tx.send(update);
        });
    }

    pub(crate) fn spawn_library_overview_refresh(&mut self) {
        if self.library_overview_in_flight {
            return;
        }
        self.library_overview_in_flight = true;
        self.library_overview_epoch += 1;
        let epoch = self.library_overview_epoch;
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let tx = self.library_updates.clone();
        tokio::spawn(async move {
            let fetched = client.request_ok(DaemonCommand::FactoryActivity {
                id: None,
                active_session_id: active_session_id.clone(),
                action: "overview".to_string(),
                run_id: None,
                spec_id: None,
                timeout_ms: None,
                rest: Map::default(),
            });
            let fetched =
                tokio::time::timeout(Duration::from_millis(UI_REQUEST_TIMEOUT_MS), fetched).await;
            let update = match fetched {
                Ok(Ok(data)) => LibraryUpdate::Overview {
                    session: active_session_id,
                    epoch,
                    data,
                },
                Ok(Err(error)) => LibraryUpdate::OverviewError {
                    session: active_session_id,
                    epoch,
                    message: format!("{error:#}"),
                },
                Err(_) => LibraryUpdate::OverviewError {
                    session: active_session_id,
                    epoch,
                    message: "timed out waiting for the Prime Agent daemon response".to_string(),
                },
            };
            let _ = tx.send(update);
        });
    }

    fn fold_overview_reply(
        cache: &mut Value,
        incoming: Value,
    ) -> Option<(Vec<LibraryRun>, Vec<String>)> {
        if !overview_reply_lists_runs(&incoming) {
            return None;
        }
        let rows = parse_overview_runs(&incoming);
        let warnings = parse_overview_warnings(&incoming);
        *cache = incoming;
        Some((rows, warnings))
    }

    fn scoped_graph_rows(&self) -> Vec<LibraryRun> {
        crate::factory_view::parse_factory_runs(&self.factory_graph)
            .into_iter()
            .map(|snapshot| LibraryRun {
                snapshot,
                owner_id: self.session_id.clone(),
                owner_name: crate::menu_panel::scrub_controls(
                    self.session_name.as_deref().unwrap_or_default(),
                ),
                saved: false,
                live_backing: true,
                rearm_pending: false,
            })
            .collect()
    }

    fn append_uncarried_scoped_rows(&self, runs: &mut Vec<LibraryRun>) {
        for scoped in self.scoped_graph_rows() {
            let carried = runs.iter().any(|run| {
                (run.owner_id == self.session_id || run.owner_id == self.active_session_id)
                    && run.snapshot.run_id == scoped.snapshot.run_id
            });
            if !carried {
                runs.push(scoped);
            }
        }
    }

    pub(crate) fn apply_library_update(&mut self, update: LibraryUpdate, view: &mut AgentView) {
        match update {
            LibraryUpdate::Overview {
                session,
                epoch,
                data,
            } => {
                self.apply_overview_update(&session, epoch, Ok(data), view);
            }
            LibraryUpdate::OverviewError {
                session,
                epoch,
                message,
            } => {
                self.apply_overview_update(&session, epoch, Err(message), view);
            }
            LibraryUpdate::Machines {
                session,
                epoch,
                data,
            } => self.apply_machines_update(&session, epoch, Ok(data), view),
            LibraryUpdate::Error {
                session,
                epoch,
                message,
            } => self.apply_machines_update(&session, epoch, Err(message), view),
            LibraryUpdate::Detail {
                session,
                epoch,
                name,
                result,
            } => {
                if session != self.active_session_id || epoch != self.library_detail_epoch {
                    return;
                }
                if let Some(library_view) = view.machines_page_mut() {
                    library_view.set_row_notice(None);
                }
                // A run page opened since covers the machines page: the reply
                // drops, so Esc returns to the list as it was left.
                if let Some(Overlay::Library(library_view)) = view.overlay.as_mut() {
                    match result {
                        Ok(data) => library_view.apply_detail(&name, &data),
                        Err(error) => library_view.set_error(Some(error)),
                    }
                }
                self.dirty = true;
            }
        }
    }

    fn apply_overview_update(
        &mut self,
        session: &str,
        epoch: u64,
        payload: Result<Value, String>,
        view: &mut AgentView,
    ) {
        self.library_overview_in_flight = false;
        if session != self.active_session_id || epoch != self.library_overview_epoch {
            return;
        }
        if let Some(library_view) = view.machines_page_mut() {
            match payload {
                Ok(data) => match Self::fold_overview_reply(&mut self.factory_overview, data) {
                    Some((rows, warnings)) => {
                        library_view.set_overview_error(None);
                        let mut rows = rows;
                        self.append_uncarried_scoped_rows(&mut rows);
                        library_view.apply_overview(rows, warnings);
                    }
                    None => {
                        library_view
                            .set_overview_error(Some(MALFORMED_OVERVIEW_REPLY_ERROR.to_string()));
                    }
                },
                Err(message) => {
                    if message.contains("unknown factory activity action") {
                        library_view.apply_overview(Self::scoped_graph_rows(self), Vec::new());
                    } else {
                        library_view.set_overview_error(Some(message));
                    }
                }
            }
        } else {
            // The page is closed; the cache still absorbs the last good reply only.
            if let Ok(data) = payload {
                if overview_reply_lists_runs(&data) {
                    self.factory_overview = data;
                }
            }
        }
        self.dirty = true;
    }

    fn apply_machines_update(
        &mut self,
        session: &str,
        epoch: u64,
        payload: Result<Value, String>,
        view: &mut AgentView,
    ) {
        if session != self.active_session_id || epoch != self.library_list_epoch {
            return;
        }
        if let Some(library_view) = view.machines_page_mut() {
            match payload {
                Ok(data) => {
                    if crate::factory_view::library_reply_lists_machines(&data) {
                        library_view.set_error(None);
                        library_view.apply_machines(
                            parse_library_machines(&data),
                            parse_library_warnings(&data),
                        );
                    } else {
                        library_view.set_error(Some(MALFORMED_LIBRARY_REPLY_ERROR.to_string()));
                    }
                }
                Err(message) => {
                    library_view.set_error(Some(message));
                }
            }
        }
        self.dirty = true;
    }
}
