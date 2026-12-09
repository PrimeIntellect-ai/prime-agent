use std::time::Duration;

use anyhow::Result;
use serde_json::{Map, Value};

use pa_types::daemon::DaemonCommand;

use super::{AgentView, Overlay};

use crate::factory_view::{
    factory_reply_lists_runs, live_run_count, parse_factory_runs, FactoryRow, FactoryView,
    FactoryViewAction, FACTORY_WATCH_TICK_MS,
};
use crate::interactive::{SelectionOrigin, SessionPanel, SessionSelection};
use crate::session_ui::{picker_viewport_rows, UI_REQUEST_TIMEOUT_MS};
use crate::subagents::{descendant_entries_with_depth, SessionIdentity};

pub(crate) enum FactoryUpdate {
    Snapshot {
        session: String,
        epoch: u64,
        data: Value,
    },
    Error {
        session: String,
        epoch: u64,
        message: String,
    },
    ChildStop {
        session: String,
        message: String,
        tone: crate::agents_view::StatusTone,
    },
    Node {
        run_id: String,
        state_id: String,
        request_epoch: u64,
        result: Result<Value, String>,
    },
    NodeFiles {
        session: String,
        run_id: String,
        state_id: String,
        result: Result<Value, String>,
    },
}

impl super::SessionUi {
    pub(crate) fn factory_activity_supported(&self) -> bool {
        self.client
            .hello()
            .get("serverCapabilities")
            .and_then(Value::as_array)
            .is_some_and(|caps| {
                caps.iter()
                    .any(|cap| cap.as_str() == Some("factory_activity"))
            })
    }

    pub(crate) fn open_factory_runs(&mut self, view: &mut AgentView, row: Option<FactoryRow>) {
        if !self.factory_activity_supported() {
            self.note(
                "The run page needs a daemon that advertises the factory lane",
                view,
            );
            return;
        }
        self.factory_view_session = Some(self.session_id.clone());
        // The run page sits over the machines page it opens from, so its close returns there.
        let run = FactoryView::from_reply(
            &self.factory_graph,
            picker_viewport_rows(view.terminal_rows()),
        );
        let page = match view.overlay.take() {
            Some(Overlay::Library(page)) => Some(Box::new(page)),
            Some(Overlay::Factory { page, .. }) => page,
            _ => None,
        };
        view.overlay = Some(Overlay::Factory { run, page });
        if let (Some(row), Some(run)) = (row, view.run_page_mut()) {
            run.select(row);
        }
        self.sync_factory_selection(view);
        self.dirty = true;
        self.spawn_factory_refresh();
    }

    pub(crate) fn open_factory_node(
        &mut self,
        view: &mut AgentView,
        run_id: &str,
        state_id: &str,
        selector: Option<(u64, u64)>,
    ) {
        if !self.factory_activity_supported() {
            let text = "The node view needs a daemon that advertises the factory lane";
            self.note(text, view);
            // The factory page covers the transcript, so the status row alone
            // would be invisible: the toast overlay sits above the page.
            self.toast(text, view);
            return;
        }
        self.factory_node_epoch += 1;
        let request_epoch = self.factory_node_epoch;
        let mut fetch_files = false;
        let mut spec_id = None;
        let mut listed_without_spec = false;
        if let Some(factory_view) = view.run_page_mut() {
            let new_mount = !factory_view
                .node
                .as_ref()
                .is_some_and(|node| node.run_id == run_id && node.state_id == state_id);
            if new_mount {
                factory_view.node = Some(crate::factory_view::node::NodeView::loading(
                    run_id, state_id,
                ));
            }
            fetch_files = factory_view
                .node
                .as_ref()
                .is_some_and(|node| node.wants_files(&self.active_session_id));
            if fetch_files {
                let focused = factory_view.focused_run();
                listed_without_spec = focused.is_some_and(|run| run.spec_id.is_empty());
                spec_id = focused
                    .map(|run| run.spec_id.clone())
                    .filter(|spec| !spec.is_empty());
            }
        }
        if let Some(node) = view
            .run_page_mut()
            .and_then(|factory_view| factory_view.node.as_mut())
        {
            node.set_request_epoch(request_epoch, selector);
            if fetch_files && spec_id.is_some() {
                node.mark_files_requested(&self.active_session_id);
            } else if fetch_files && listed_without_spec {
                // A run with no spec id has no machine to read files from:
                // the files document reports none instead of loading forever.
                node.set_files(crate::factory_view::node::NodeFiles::default());
            }
        }
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let run_id = run_id.to_string();
        let state_id = state_id.to_string();
        let tx = self.factory_updates.clone();
        let files_run_id = run_id.clone();
        let files_state_id = state_id.clone();
        tokio::spawn(async move {
            let mut rest = Map::default();
            if let Some((entry, instance)) = selector {
                rest.insert("entry".to_string(), Value::from(entry));
                rest.insert("instance".to_string(), Value::from(instance));
            }
            let fetched = tokio::time::timeout(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                client.request_ok(DaemonCommand::FactoryActivity {
                    id: None,
                    active_session_id,
                    action: "node".to_string(),
                    run_id: Some(run_id.clone()),
                    spec_id: Some(state_id.clone()),
                    timeout_ms: None,
                    rest,
                }),
            )
            .await;
            let result = match fetched {
                Ok(Ok(data)) => Ok(data),
                Ok(Err(error)) => Err(format!("{error:#}")),
                Err(_) => Err("the node request timed out".to_string()),
            };
            let _ = tx.send(FactoryUpdate::Node {
                run_id,
                state_id,
                request_epoch,
                result,
            });
        });
        if let Some(spec_id) = spec_id.filter(|_| fetch_files) {
            let client = self.client.clone();
            let session = self.active_session_id.clone();
            let run_id = files_run_id;
            let state_id = files_state_id;
            let tx = self.factory_updates.clone();
            tokio::spawn(async move {
                let request = DaemonCommand::FactoryActivity {
                    id: None,
                    active_session_id: session.clone(),
                    action: "library".to_string(),
                    run_id: None,
                    spec_id: Some(spec_id),
                    timeout_ms: None,
                    rest: Map::default(),
                };
                let result = client
                    .request_ok_with_timeout(
                        request,
                        crate::daemon_client::LONG_RUNNING_REQUEST_TIMEOUT_MS,
                    )
                    .await
                    .map_err(|error| format!("{error:#}"));
                let _ = tx.send(FactoryUpdate::NodeFiles {
                    session,
                    run_id,
                    state_id,
                    result,
                });
            });
        }
        self.dirty = true;
    }

    pub(crate) async fn handle_factory_view_key(
        &mut self,
        key: crossterm::event::KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = super::key_event_to_id(&key) else {
            return Ok(());
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::Factory { run, .. }) => {
                Some(run.handle_key(&id, view.editor.keybindings()))
            }
            _ => None,
        };
        self.sync_factory_selection(view);
        match action {
            Some(FactoryViewAction::None) | None => {}
            Some(FactoryViewAction::Close) => {
                self.factory_selected_run = None;
                self.factory_view_session = None;
                match view.overlay.take() {
                    Some(Overlay::Factory {
                        page: Some(page), ..
                    }) => view.overlay = Some(Overlay::Library(*page)),
                    _ => {
                        self.close_panel_to_agents_view();
                    }
                }
                self.dirty = true;
            }
            Some(FactoryViewAction::Open { child_id }) => self.open_factory_child(view, &child_id),
            Some(FactoryViewAction::OpenNode {
                run_id,
                state_id,
                selector,
            }) => {
                self.open_factory_node(view, &run_id, &state_id, selector);
            }
            Some(FactoryViewAction::Stop { run_id }) => {
                self.factory_control(view, "stop", run_id).await?;
            }
            Some(FactoryViewAction::StopChild { child_id, label }) => {
                self.stop_factory_child(child_id, label);
            }
            Some(FactoryViewAction::Resume { run_id }) => {
                self.factory_control(view, "resume", run_id).await?;
            }
        }
        Ok(())
    }

    /// Open a state's child session: hand off like `/resume <session>`
    /// (the selection plus the leave-now signal), with the child's depth
    /// and this page on its selected row as the origin leaving the child
    /// returns to. A child the roster cannot open yet reports on the
    /// page's error line.
    fn open_factory_child(&mut self, view: &mut AgentView, child_id: &str) {
        if let Some((selection, rlm_depth)) =
            factory_child_selection(&self.roster, &self.session_identity(), child_id)
        {
            self.pending_selection = Some(selection);
            self.pending_selection_rlm_depth = rlm_depth;
            self.pending_selection_origin = Some(SelectionOrigin {
                panel: SessionPanel::FactoryRuns {
                    row: view.run_page().and_then(FactoryView::selected_row).cloned(),
                    node: view
                        .run_page()
                        .and_then(|factory_view| factory_view.node.as_ref())
                        .map(super::super::factory_view::node::NodeView::target),
                },
                closes_to_agents_view: self.panel_returns_to_agents_view,
            });
            self.exit_requested = true;
        } else if let Some(factory_view) = view.run_page_mut() {
            factory_view.set_error(Some(format!(
                "cannot open {child_id}: no live runtime or saved session yet"
            )));
        }
        self.dirty = true;
    }

    fn stop_factory_child(&mut self, child_id: String, label: String) {
        let action = crate::agents_view::DeleteAction::StopSubagent {
            active_session_id: self.active_session_id.clone(),
            child_id,
            name: label,
        };
        let client = self.client.clone();
        let tx = self.factory_updates.clone();
        let session = self.active_session_id.clone();
        tokio::spawn(async move {
            let (message, tone) = match tokio::time::timeout(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                crate::agents_view::execute_delete_action(&client, &action),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => (
                    "timed out waiting for the Prime Agent daemon response".to_string(),
                    crate::agents_view::StatusTone::Error,
                ),
            };
            let _ = tx.send(FactoryUpdate::ChildStop {
                session,
                message,
                tone,
            });
        });
    }

    async fn factory_control(
        &mut self,
        view: &mut AgentView,
        action: &str,
        run_id: String,
    ) -> Result<()> {
        match self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::FactoryActivity {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    action: action.to_string(),
                    run_id: Some(run_id.clone()),
                    spec_id: None,
                    timeout_ms: None,
                    rest: Map::default(),
                },
            )
            .await
        {
            Ok(data) => {
                let state = data
                    .get("state")
                    .and_then(Value::as_str)
                    .map_or_else(|| action.to_string(), crate::menu_panel::scrub_controls);
                self.toast(&format!("Factory run {run_id} is now {state}"), view);
            }
            Err(error) => {
                if let Some(factory_view) = view.run_page_mut() {
                    factory_view.set_error(Some(format!("{error:#}")));
                } else {
                    self.error_row(&format!("{error:#}"), view);
                }
            }
        }
        self.spawn_factory_refresh();
        Ok(())
    }

    pub(crate) async fn live_factory_runs(&mut self) -> Option<usize> {
        let reply = match self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::FactoryActivity {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    action: "graph".to_string(),
                    run_id: None,
                    spec_id: None,
                    timeout_ms: None,
                    rest: Map::default(),
                },
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) if crate::daemon_client::is_kernel_not_running(&error) => {
                return Some(0);
            }
            Err(_) => return None,
        };
        if !factory_reply_lists_runs(&reply) {
            return None;
        }
        Some(live_run_count(&reply))
    }

    pub(crate) fn spawn_factory_refresh(&mut self) {
        if !self.factory_activity_supported() {
            return;
        }
        if self.factory_refresh_in_flight {
            self.factory_refresh_queued = true;
            return;
        }
        self.factory_refresh_in_flight = true;
        self.factory_list_epoch += 1;
        let epoch = self.factory_list_epoch;
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let selected_run = self.factory_selected_run.clone();
        let tx = self.factory_updates.clone();
        tokio::spawn(async move {
            let cycle = async {
                if let Some(run_id) = selected_run {
                    let _ = client
                        .request_ok(DaemonCommand::FactoryActivity {
                            id: None,
                            active_session_id: active_session_id.clone(),
                            action: "watch".to_string(),
                            run_id: Some(run_id),
                            spec_id: None,
                            timeout_ms: Some(FACTORY_WATCH_TICK_MS),
                            rest: Map::default(),
                        })
                        .await;
                }
                client
                    .request_ok(DaemonCommand::FactoryActivity {
                        id: None,
                        active_session_id: active_session_id.clone(),
                        action: "graph".to_string(),
                        run_id: None,
                        spec_id: None,
                        timeout_ms: None,
                        rest: Map::default(),
                    })
                    .await
            };
            let fetched =
                tokio::time::timeout(Duration::from_millis(UI_REQUEST_TIMEOUT_MS), cycle).await;
            match fetched {
                Ok(Ok(data)) => {
                    let _ = tx.send(FactoryUpdate::Snapshot {
                        session: active_session_id,
                        epoch,
                        data,
                    });
                }
                Ok(Err(error)) => {
                    let _ = tx.send(FactoryUpdate::Error {
                        session: active_session_id,
                        epoch,
                        message: format!("{error:#}"),
                    });
                }
                Err(_) => {
                    let _ = tx.send(FactoryUpdate::Error {
                        session: active_session_id,
                        epoch,
                        message: "timed out waiting for the Prime Agent daemon response"
                            .to_string(),
                    });
                }
            }
        });
    }

    fn fold_factory_reply(
        cache: &mut Value,
        incoming: Value,
    ) -> Option<Vec<crate::factory_view::FactoryRunSnapshot>> {
        if !crate::factory_view::factory_reply_lists_runs(&incoming) {
            return None;
        }
        let runs = parse_factory_runs(&incoming);
        *cache = incoming;
        Some(runs)
    }

    pub(crate) fn apply_factory_update(&mut self, update: FactoryUpdate, view: &mut AgentView) {
        let update = match update {
            // The epoch alone names a node request: it is unique per session UI, and a
            // cross-session switch unmounts the page. A reply addressed to the active id a
            // same-session reattach replaced still settles its request, so the run refresh
            // keeps refetching the node.
            FactoryUpdate::Node {
                run_id,
                state_id,
                request_epoch,
                result,
            } => {
                let node = view
                    .run_page_mut()
                    .and_then(|factory_view| factory_view.node.as_mut())
                    .filter(|node| node.run_id == run_id && node.state_id == state_id);
                self.dirty |=
                    node.is_some_and(|node| node.apply_request_result(request_epoch, result));
                return;
            }
            FactoryUpdate::NodeFiles {
                session,
                run_id,
                state_id,
                result,
            } => {
                if session == self.active_session_id {
                    let node = view
                        .run_page_mut()
                        .and_then(|factory_view| factory_view.node.as_mut())
                        .filter(|node| node.run_id == run_id && node.state_id == state_id);
                    if let Some(node) = node {
                        match result {
                            Ok(data) => {
                                node.set_files(crate::factory_view::node::NodeFiles::parse(&data));
                            }
                            Err(message) => node.set_files_error(&message),
                        }
                    }
                    self.dirty = true;
                }
                return;
            }
            other => other,
        };
        let (session, epoch, payload) = match update {
            FactoryUpdate::Snapshot {
                session,
                epoch,
                data,
            } => (session, epoch, Ok(data)),
            FactoryUpdate::Error {
                session,
                epoch,
                message,
            } => (session, epoch, Err(message)),
            FactoryUpdate::Node { .. } | FactoryUpdate::NodeFiles { .. } => {
                return;
            }
            FactoryUpdate::ChildStop {
                session,
                message,
                tone,
            } => {
                if session == self.active_session_id {
                    match tone {
                        crate::agents_view::StatusTone::Muted => self.toast(&message, view),
                        crate::agents_view::StatusTone::Warning
                        | crate::agents_view::StatusTone::Error => {
                            if let Some(factory_view) = view.run_page_mut() {
                                factory_view.set_error(Some(message));
                            } else {
                                self.toast(&message, view);
                            }
                        }
                    }
                    self.dirty = true;
                    self.spawn_factory_refresh();
                }
                return;
            }
        };
        self.factory_refresh_in_flight = false;
        let queued = std::mem::take(&mut self.factory_refresh_queued);
        if session != self.active_session_id || epoch != self.factory_list_epoch {
            if queued {
                self.spawn_factory_refresh();
            }
            return;
        }
        match payload {
            Ok(data) => match Self::fold_factory_reply(&mut self.factory_graph, data) {
                Some(runs) => {
                    if let Some(factory_view) = view.run_page_mut() {
                        factory_view.set_error(None);
                        factory_view.apply_runs(runs);
                    }
                    // A mounted node view refreshes with the run: its
                    // instance list and document follow the live state.
                    let target = view
                        .run_page()
                        .and_then(|factory_view| factory_view.node.as_ref())
                        .filter(|node| !node.request_in_flight())
                        .map(crate::factory_view::node::NodeView::target);
                    if let Some(target) = target {
                        self.open_factory_node(
                            view,
                            &target.run_id,
                            &target.state_id,
                            target.instance,
                        );
                    }
                }
                None => {
                    if let Some(factory_view) = view.run_page_mut() {
                        factory_view.set_error(Some(
                            crate::factory_view::MALFORMED_REPLY_ERROR.to_string(),
                        ));
                    }
                }
            },
            Err(message) => {
                if let Some(factory_view) = view.run_page_mut() {
                    factory_view.set_error(Some(message));
                }
            }
        }
        self.sync_factory_selection(view);
        self.sync_activity_dock(view);
        self.dirty = true;
        if queued {
            self.spawn_factory_refresh();
        }
    }

    pub(crate) fn sync_factory_selection(&mut self, view: &AgentView) {
        self.factory_selected_run = view
            .run_page()
            .and_then(FactoryView::selected_run)
            .map(|run| run.run_id.clone())
            .filter(|run_id| !run_id.is_empty());
    }
}

fn factory_child_selection(
    roster: &[Value],
    session: &SessionIdentity,
    child_id: &str,
) -> Option<(SessionSelection, Option<u32>)> {
    let summary = descendant_entries_with_depth(roster, session)
        .into_iter()
        .filter(|(_, depth)| *depth == 1)
        .filter_map(|(entry, _)| entry.get("summary"))
        .find(|summary| summary.get("rlmChildId").and_then(Value::as_str) == Some(child_id))?;
    let rlm_depth = summary
        .get("rlmDepth")
        .and_then(Value::as_u64)
        .map(|depth| depth as u32);
    Some((SessionSelection::open_summary(summary)?, rlm_depth))
}

#[cfg(test)]
mod fold_tests {
    use super::super::SessionUi;
    use super::{factory_child_selection, SessionIdentity, SessionSelection};
    use serde_json::json;

    #[test]
    fn a_factory_child_resolves_to_attach_or_resume_via_the_roster() {
        let child = |agent: &str, child_id: &str, parent: &str, extra: serde_json::Value| {
            let mut summary = json!({
                "runtimeKind": "subagent",
                "rlmChildId": child_id,
                "parentActiveSessionId": parent,
            });
            summary
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({ "agentId": agent, "summary": summary })
        };
        let roster = vec![
            child(
                "a",
                "review-1",
                "root",
                json!({ "activeSessionId": "live-a", "rlmDepth": 1 }),
            ),
            child("b", "fix-1", "root", json!({ "sessionFile": "/s/b.jsonl" })),
            child(
                "c",
                "deep-1",
                "live-a",
                json!({ "activeSessionId": "live-c" }),
            ),
        ];
        let root = SessionIdentity::new(Some("root".to_string()), None, None);
        assert_eq!(
            factory_child_selection(&roster, &root, "review-1"),
            Some((SessionSelection::Attach("live-a".to_string()), Some(1)))
        );
        assert_eq!(
            factory_child_selection(&roster, &root, "fix-1"),
            Some((SessionSelection::Resume("/s/b.jsonl".into()), None))
        );
        assert_eq!(factory_child_selection(&roster, &root, "deep-1"), None);
        assert_eq!(factory_child_selection(&roster, &root, "missing"), None);
    }

    #[test]
    fn a_malformed_batch_never_replaces_the_cached_reply() {
        let mut cache = json!({"runs": [{"runId": "r1", "machine": {}}]});
        let taken = SessionUi::fold_factory_reply(&mut cache, json!({"boom": true}));
        assert!(
            taken.is_none(),
            "a reply without the runs list is not taken"
        );
        assert_eq!(
            cache["runs"][0]["runId"], "r1",
            "the last good reply survives the malformed fold"
        );
        let taken = SessionUi::fold_factory_reply(
            &mut cache,
            json!({"runs": [{"runId": "r2", "machine": {}}]}),
        );
        let runs = taken.expect("the well-formed batch is taken");
        assert_eq!(runs.len(), 1);
        assert_eq!(cache["runs"][0]["runId"], "r2");
    }
}
