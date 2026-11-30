//! The activity dock and its group views, the roster-driven subagent
//! summary, the goal and info panels, and the retry-episode collapse.

use super::{
    key_event_to_id, mpsc, paused_heartbeat_count, picker_viewport_rows, tray_goal_label,
    AgentView, BashActivityUpdate, CommandCatalogUpdate, DaemonCommand, DockFocusSource,
    FactoryUpdate, GoalPanel, HeartbeatsUpdate, InfoContent, InfoPanelAction, KeyEvent, Map,
    Overlay, Result, SessionUi, Value,
};
use crate::user_choice::UserChoiceAnswer;

pub(crate) struct ActivityUpdates {
    pub heartbeats: mpsc::UnboundedSender<HeartbeatsUpdate>,
    pub bash: mpsc::UnboundedSender<BashActivityUpdate>,
    pub factory: mpsc::UnboundedSender<FactoryUpdate>,
    pub library: mpsc::UnboundedSender<crate::session_ui::LibraryUpdate>,
    pub commands: mpsc::UnboundedSender<CommandCatalogUpdate>,
}

impl SessionUi {
    /// Subscribe this client to the live agent roster: the snapshot seeds the subagent summary
    /// counts, `roster_update` pushes keep them live. A failed subscription degrades to no counts.
    pub(super) async fn subscribe_roster(&mut self) {
        let snapshot = self
            .client
            .request(DaemonCommand::RosterSubscribe {
                id: None,
                rest: Map::default(),
            })
            .await;
        if let Ok(response) = snapshot {
            if response.success {
                self.roster = response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("roster"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
        }
    }

    /// Apply one roster push: `changed` upserts by agent id, `removed` deletes,
    /// `resync` replaces the whole roster.
    pub(super) fn apply_roster_update(
        &mut self,
        changed: Vec<Value>,
        removed: Vec<String>,
        resync: bool,
    ) {
        if resync {
            self.roster.clear();
        }
        for entry in changed {
            let Some(agent_id) = entry.get("agentId").and_then(Value::as_str) else {
                continue;
            };
            if let Some(existing) = self
                .roster
                .iter_mut()
                .find(|row| row.get("agentId").and_then(Value::as_str) == Some(agent_id))
            {
                *existing = entry;
            } else {
                self.roster.push(entry);
            }
        }
        for agent_id in removed {
            self.roster.retain(|row| {
                row.get("agentId").and_then(Value::as_str) != Some(agent_id.as_str())
            });
        }
    }

    /// This session's family-addressing identity: the keys its roster
    /// children reference it by.
    pub(super) fn session_identity(&self) -> crate::subagents::SessionIdentity {
        crate::subagents::SessionIdentity::new(
            (!self.active_session_id.is_empty()).then(|| self.active_session_id.clone()),
            (!self.session_id.is_empty()).then(|| self.session_id.clone()),
            self.session_file.clone(),
        )
    }

    /// Refresh the activity dock and the title's cost (the only writer
    /// of `chrome.cost_usd`).
    pub(super) fn update_subagent_summary(&mut self, view: &mut AgentView) {
        let identity = self.session_identity();
        self.subagent_counts = crate::subagents::count_descendants(&self.roster, &identity);
        // The title's spend is the family rollup the agents view bills the
        // session's row.
        view.chrome.cost_usd = crate::subagents::family_cost(&self.roster, &identity);
        let dock = self.activity_dock_state();
        // A focused selection must stay on a rendered group: only the goal group can leave the dock
        // (its goal ended), and the selection steps back to the group that is now last.
        if self.subagents_focused && !dock.groups().contains(&self.activity_group) {
            self.activity_group =
                dock.step(self.activity_group, crate::chrome::ActivityDirection::Prev);
        }
        view.chrome.activity = Some(crate::chrome::ActivityDock {
            selected: self.activity_group,
            focused: self.subagents_focused,
            ..dock
        });
        if let Some(Overlay::Bash(bash_view)) = view.overlay.as_mut() {
            bash_view.apply_activities(crate::bash_view::parse_bash_activities(
                &self.bash_activities,
            ));
        }
    }

    /// The dock's feed state: the live counts and each group's details, the goal row's label, and
    /// the selection/focus the caller owns. A group renders exactly when it stays traversable.
    pub(super) fn activity_dock_state(&self) -> crate::chrome::ActivityDock {
        // The dock is the goal's one chrome surface (the operator's 2026-09-24 directive): every
        // live state renders its row — pursuing reads the elapsed time, the paused and
        // budget-limited states keep their label here.
        let goal_label = tray_goal_label(&self.goal_view.goal);
        // The dock's shells group lists only runs actively running right now (operator scoping):
        // finished runs stay in the bash view.
        let shell_rows = crate::bash_view::parse_bash_activities(&self.bash_activities);
        let shells = crate::bash_view::dock_shell_items(&shell_rows);
        // The dock's machines group lists live runs only — the view's one liveness rule
        // (`FactoryRunSnapshot::is_live`: a live state, or children still in flight — a `done`
        // run whose resident children still run keeps its entry like its panel and its stop
        // control). Fully terminal runs stay as panels inside the run page, never in the
        // dock — the shells group's running-only scoping, one lane over.
        let runs = crate::factory_view::parse_factory_runs(&self.factory_graph);
        let factory_runs = crate::factory_view::dock_factory_items(&runs);
        // The dock's subagent count is the live running count only:
        // idle and dead registry rows (passivated children the ledger
        // still seeds) never bloat the collapsed indicator — the expanded
        // row breaks them out.
        crate::chrome::ActivityDock {
            subagents_running_direct: self.subagent_counts.running_direct,
            subagents_running_nested: self.subagent_counts.running_nested,
            subagents_idle: self.subagent_counts.idle,
            subagents_inactive: self.subagent_counts.inactive,
            heartbeats: self.heartbeat_catalog.len(),
            heartbeats_active: crate::heartbeats_picker::dock_heartbeat_items(
                &self.heartbeat_catalog,
                crate::agents_view_state::now_ms(),
            ),
            heartbeats_paused: paused_heartbeat_count(&self.heartbeat_catalog),
            shells,
            shells_persistent: crate::bash_view::ShellCounts::of(&shell_rows).persistent,
            factory_runs,
            factory_running: crate::factory_view::FactoryRunCounts::of(&runs).running,
            // The group renders exactly while the daemon advertises the
            // lane: the factory's opt-in gate (a daemon without the
            // factory lane never mounts the group).
            factory_group: self.factory_activity_supported(),
            goal_label,
            selected: self.activity_group,
            focused: self.subagents_focused,
        }
    }

    /// The editor's Down and Alt+A hand focus to the dock, which expands it.
    pub(super) fn focus_subagents_summary(
        &mut self,
        source: &DockFocusSource,
        view: &mut AgentView,
    ) -> bool {
        // The tray override label blocks the hand-off (the exit hint or the
        // streaming follow-up hint over a non-empty draft).
        if self.tray_override(view).is_some() {
            return false;
        }
        match source {
            DockFocusSource::PromptDown => {
                // The prompt's Down always enters the dock, whatever its
                // counts (the operator's 2026-10-01 consistency ruling: an
                // all-zero dock, or one with only shells running, must stay
                // reachable — TS `SubagentSummaryLine.isSelectable()` gated
                // this on existing subagents, a sanctioned divergence). The
                // grab lands on the top row; Up/Down walk the rest.
                self.activity_group = crate::chrome::ActivityGroup::Subagents;
            }
            DockFocusSource::Shortcut => {}
        }
        self.subagents_focused = true;
        self.update_subagent_summary(view);
        true
    }

    /// Open the scoped agents view from the focused summary line: the session
    /// detaches and the agents view reopens scoped to this session's subtree.
    pub(super) fn open_scoped_agents_view(&mut self, view: &mut AgentView) {
        self.subagents_focused = false;
        self.update_subagent_summary(view);
        // `tui subagents open`: fire-and-forget.
        if let Some(telemetry) = self.telemetry.clone() {
            let children_total = self.subagent_counts.total as u64;
            tokio::spawn(async move {
                telemetry.subagents_view_opened(children_total).await;
            });
        }
        self.scoped_agents_view = Some(crate::agents_view::AgentsViewScope {
            active_session_id: Some(self.active_session_id.clone()),
            session_id: Some(self.session_id.clone()),
            session_name: self.session_name.clone(),
        });
        self.open_agents_view = true;
        self.exit_requested = true;
        self.dirty = true;
    }

    fn emit_activity_opened(&self, kind: &'static str) {
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.activity_opened(kind).await;
            });
        }
    }

    /// The dock group a plain click opens (operator directive 2026-09-29): a click moves the dock's
    /// selection to the clicked group, takes the focus, and opens the group's own view.
    pub(crate) fn open_dock_group_from_click(
        &mut self,
        group: crate::chrome::ActivityGroup,
        view: &mut AgentView,
    ) {
        self.activity_group = group;
        self.subagents_focused = true;
        self.update_subagent_summary(view);
        self.open_dock_group_view(view);
    }

    /// The tray's `← manage` hint click performs the hinted action (operator directive 2026-09-29):
    /// the left arrow's agents-back handoff, gated the same way as `app.agents.back` (a
    /// `--no-session` run reports that like the key).
    pub(crate) fn open_agents_view_from_hint(&mut self, view: &mut AgentView) {
        if self.return_to_agents_view {
            self.open_agents_view = true;
            self.exit_requested = true;
        } else {
            self.note(
                "The agents view needs a daemon-hosted session; start normally (without --no-session) to browse sessions",
                view,
            );
        }
        self.dirty = true;
    }

    /// Mount the panel an agents-view activity line (or a return to the page that requested the
    /// session just left) asked for; with `closes_to_agents_view`, its close returns to the agents
    /// view.
    pub(crate) fn open_agents_view_panel(
        &mut self,
        panel: crate::interactive::SessionPanel,
        closes_to_agents_view: bool,
        view: &mut AgentView,
    ) {
        match panel {
            crate::interactive::SessionPanel::Shells { shell_id } => {
                self.open_bash_view(view);
                if let (Some(id), Some(Overlay::Bash(bash_view))) =
                    (shell_id, view.overlay.as_mut())
                {
                    bash_view.select(&id);
                }
            }
            // The machines page; a return from a state's child session
            // reopens the run page on its row, over the machines page —
            // the agents-view line opens the page alone, and only that
            // open counts as a new adoption.
            crate::interactive::SessionPanel::FactoryRuns { row, node } => {
                self.open_factory_page(view, /*user_initiated*/ row.is_none());
                if row.is_some() {
                    self.open_factory_runs(view, row);
                }
                // A return from a node's child session remounts the node
                // view it jumped from, on the instance it had selected.
                if let Some(node) = node {
                    self.open_factory_node(view, &node.run_id, &node.state_id, node.instance);
                }
            }
        }
        self.panel_returns_to_agents_view = closes_to_agents_view
            && matches!(
                view.overlay,
                Some(Overlay::Bash(_) | Overlay::Library(_) | Overlay::Factory { .. })
            );
    }

    /// The close of a panel the agents view requested hands the pane back to it; returns whether
    /// it did.
    pub(super) fn close_panel_to_agents_view(&mut self) -> bool {
        if !std::mem::take(&mut self.panel_returns_to_agents_view) {
            return false;
        }
        self.open_agents_view = true;
        self.exit_requested = true;
        true
    }

    /// The dock's Enter hand-off (the operator's direct-navigation redesign):
    /// the focused group opens its own view directly, no intermediate list.
    pub(super) fn open_dock_group_view(&mut self, view: &mut AgentView) {
        match self.activity_group {
            crate::chrome::ActivityGroup::Subagents => {
                self.emit_activity_opened("subagents");
                // A run that cannot open the scoped agents view shows the note instead of
                // leaving the session view.
                if self.return_to_agents_view {
                    self.open_scoped_agents_view(view);
                } else {
                    self.subagents_focused = false;
                    self.update_subagent_summary(view);
                    self.note(
                        "The agents view needs a daemon-hosted session; start normally (without --no-session) to browse sessions",
                        view,
                    );
                }
            }
            crate::chrome::ActivityGroup::Heartbeats => {
                self.emit_activity_opened("heartbeats");
                self.open_heartbeats_view(view);
            }
            crate::chrome::ActivityGroup::Bash => {
                self.emit_activity_opened("bash");
                self.open_bash_view(view);
            }
            crate::chrome::ActivityGroup::Factory => {
                self.emit_activity_opened("factory");
                self.open_factory_page(view, /*user_initiated*/ true);
            }
            crate::chrome::ActivityGroup::Goal => {
                self.emit_activity_opened("goal");
                self.open_goal_panel(view);
            }
        }
    }

    /// The dock's goal row opens the read-only goal panel (the operator's
    /// 2026-09-24 directive).
    fn open_goal_panel(&mut self, view: &mut AgentView) {
        view.overlay = Some(Overlay::Goal(GoalPanel {
            goal: self.goal_view.goal.clone(),
            // The panel renders inside this row budget: a multi-screen objective clips (with a
            // marker) instead of growing the dock past the frame, which would front-crop the title
            // away.
            viewport_rows: picker_viewport_rows(view.terminal_rows()),
        }));
        self.subagents_focused = false;
        self.update_subagent_summary(view);
        self.dirty = true;
    }

    /// Open the read-only info panel over the editor dock (the operator's 2026-09-26 directive: the
    /// client info displays render as the docked popup panel instead of flooding the transcript).
    /// ESC closes with the transcript untouched.
    pub(super) fn open_info_panel(
        &mut self,
        view: &mut AgentView,
        title: Option<String>,
        content: InfoContent,
    ) {
        view.overlay = Some(Overlay::Info(crate::info_panel::InfoPanel::new(
            title, content,
        )));
        self.dirty = true;
    }

    /// The goal panel owns the frame while open: the close and back
    /// keys dismiss it; every other key is consumed (a read-only view).
    pub(super) fn handle_goal_panel_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        if view.editor.keybindings().matches(&id, "tui.select.cancel")
            || view.editor.keybindings().matches(&id, "app.modal.back")
            || view.editor.keybindings().matches(&id, "app.clear")
        {
            view.overlay = None;
            // The exit restores the dock's own group (the operator's 2026-09-26
            // panel-exit ruling).
            self.focus_activity_dock(view);
            self.dirty = true;
        }
        Ok(())
    }

    /// One key press while a pending `rlm.ask_user_choice` question owns the
    /// dock: the answer goes to the daemon off the UI loop, and the panel
    /// stays inert until the question's settle arrives.
    pub(super) fn handle_user_choice_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let Some(reply) = view.user_choice.handle_key(view.editor.keybindings(), &id) else {
            return Ok(());
        };
        self.dirty = true;
        let (index, cancel) = match reply.answer {
            UserChoiceAnswer::Index(index) => (Some(index), None),
            UserChoiceAnswer::Cancel => (None, Some(true)),
        };
        let choice_id = reply.choice_id.clone();
        let command = DaemonCommand::AnswerUserChoice {
            id: None,
            active_session_id: self.active_session_id.clone(),
            choice_id: reply.choice_id,
            index,
            cancel,
            rest: Map::default(),
        };
        let client = self.client.clone();
        let outcomes = self.choice_answers.clone();
        tokio::spawn(async move {
            // The outcome rides the UI loop's channel: a failure must
            // re-enable the still-pending question, which only the loop
            // (holding the view) can do.
            let error = client
                .request_ok(command)
                .await
                .err()
                .map(|error| format!("{error:#}"));
            let _ = outcomes.send(crate::user_choice::AnswerOutcome { choice_id, error });
        });
        Ok(())
    }

    /// The info panel owns the frame while open: the navigation keys scroll its
    /// window, the close keys dismiss it, every other key is consumed.
    pub(super) fn handle_info_panel_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        if let Some(Overlay::Info(panel)) = view.overlay.as_mut() {
            if panel.handle_key(&id, view.editor.keybindings()) == InfoPanelAction::Close {
                view.overlay = None;
            }
        }
        self.dirty = true;
        Ok(())
    }

    /// The heartbeat countdowns ride the run loop's 2s bash-activity poll: the expanded dock
    /// recounts, and the open `/heartbeats` view repaints its next-run column (the collapsed line
    /// carries no time label, so it skips both).
    pub(crate) fn refresh_heartbeat_countdowns(&mut self, view: &mut AgentView) {
        if self.subagents_focused {
            self.sync_activity_dock(view);
        }
        if matches!(view.overlay, Some(Overlay::Heartbeats(_))) {
            self.dirty = true;
        }
    }

    /// The activity dock follows the scoped heartbeat catalog (the tray no
    /// longer carries a heartbeat count beside the model name).
    pub(crate) fn sync_activity_dock(&mut self, view: &mut AgentView) {
        let previous = view.chrome.activity.clone();
        self.update_subagent_summary(view);
        if previous != view.chrome.activity {
            self.dirty = true;
        }
    }
}

/// The retry-episode collapse (SANCTIONED DIVERGENCE from TS, operator ruling 2026-09-23): pop the
/// trailing failed-attempt error row the retry supersedes, leaving the transient loader while the
/// episode runs and the durable outcome row at the settle. No-op on anything else.
pub(crate) fn pop_superseded_attempt_row(view: &mut AgentView) -> bool {
    if view
        .chat
        .last()
        .is_some_and(crate::snapshot::is_superseded_attempt_row)
    {
        view.pop_chat_entry().is_some()
    } else {
        false
    }
}

#[cfg(test)]
mod activity_dock_counts_tests {
    use super::paused_heartbeat_count;
    use crate::heartbeats_picker::{parse_heartbeat_job, HeartbeatEntry};
    use serde_json::json;

    fn entry(job_json: &serde_json::Value) -> HeartbeatEntry {
        HeartbeatEntry {
            job: parse_heartbeat_job(job_json).expect("job parses"),
            session_name: None,
            first_message: None,
        }
    }

    fn job(id: &str, status: &str) -> serde_json::Value {
        json!({
            "id": id,
            "status": status,
            "source": "heartbeat",
            "activeSessionId": "live-1",
            "sessionId": "sess-1",
            "schedule": {"kind": "interval", "expression": "every 30m"},
        })
    }

    #[test]
    fn dock_counts_heartbeats_and_paused() {
        let labeled = entry(&job("labeled", "active"));
        let mut unlabeled = job("unlabeled", "active");
        unlabeled["label"] = serde_json::Value::Null;
        let unlabeled = entry(&unlabeled);
        let paused = entry(&job("b", "paused"));
        let catalog = vec![labeled, unlabeled, paused];
        assert_eq!(catalog.len(), 3);
        assert_eq!(paused_heartbeat_count(&catalog), 1);
        let active = vec![entry(&job("a", "active")), entry(&job("c", "active"))];
        assert_eq!(paused_heartbeat_count(&active), 0);
    }

    /// Operator scoping divergence (TS `scopeHeartbeatsToSession` kept the
    /// children's jobs — the divergence lives in the caller).
    #[test]
    fn dock_heartbeats_scope_to_the_current_session_only() {
        let own = entry(&job("own", "active"));
        // The child's durable session differs: with an empty child-id
        // list it must drop even though its active id also differs.
        let mut child = job("child", "active");
        child["activeSessionId"] = json!("child-live");
        child["sessionId"] = json!("sess-child");
        let child = entry(&child);
        let scoped = crate::heartbeats_picker::scope_heartbeats(
            vec![own, child],
            Some("live-1"),
            Some("sess-1"),
            &[],
        );
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].job.id, "own");
    }

    #[test]
    fn dock_bash_counts_only_running_runs() {
        let activities = crate::bash_view::parse_bash_activities(&json!({"activities": [
            {"id":"a","command":"sleep 1","status":"running"},
            {"id":"b","command":"echo hi","status":"finished","exitCode":0},
            {"id":"c","command":"sleep 2","status":"running"},
        ]}));
        let running = activities
            .iter()
            .filter(|activity| activity.running())
            .count();
        assert_eq!(running, 2, "finished runs never inflate the indicator");
        assert_eq!(activities.len(), 3);
    }
}

#[cfg(test)]
mod retry_collapse_tests {
    use super::pop_superseded_attempt_row;
    use crate::chat::{ChatEntry, StatusKind};
    use crate::theme::{ColorMode, Theme};
    use crate::view::AgentView;

    fn view_with(entries: Vec<ChatEntry>) -> AgentView {
        let mut view = AgentView::new(Theme::builtin("prime", ColorMode::TrueColor));
        for entry in entries {
            view.push_entry(entry);
        }
        view
    }

    fn failed_attempt(text: &str) -> ChatEntry {
        ChatEntry::Assistant(Box::new(crate::chat::AssistantMessage {
            blocks: Vec::new(),
            has_tool_calls: false,
            streaming: false,
            error: Some(format!("Error: {text}")),
            aborted: false,
        }))
    }

    fn aborted_attempt() -> ChatEntry {
        ChatEntry::Assistant(Box::new(crate::chat::AssistantMessage {
            blocks: Vec::new(),
            has_tool_calls: false,
            streaming: false,
            error: Some("Operation aborted".to_string()),
            aborted: true,
        }))
    }

    #[test]
    fn pops_only_the_superseded_failed_attempt() {
        let mut view = view_with(vec![
            ChatEntry::User {
                text: "hi".to_string(),
            },
            failed_attempt("429 Too many concurrent requests"),
        ]);
        assert!(pop_superseded_attempt_row(&mut view));
        assert_eq!(view.chat_len(), 1, "only the user row remains");
        // A second pop finds nothing: exactly one row per attempt.
        assert!(!pop_superseded_attempt_row(&mut view));

        // An abort row never pops (aborts are not retried).
        let mut view = view_with(vec![aborted_attempt()]);
        assert!(!pop_superseded_attempt_row(&mut view));

        // A tool-carrying failure never pops (the cards carry the failure).
        let mut view = view_with(vec![ChatEntry::Assistant(Box::new(
            crate::chat::AssistantMessage {
                blocks: Vec::new(),
                has_tool_calls: true,
                streaming: false,
                error: Some("Error: mid-run failure".to_string()),
                aborted: false,
            },
        ))]);
        assert!(!pop_superseded_attempt_row(&mut view));

        // A status row (the episode outcome) never pops.
        let mut view = view_with(vec![ChatEntry::Status {
            text: "Recovered after 2 retries: provider down".to_string(),
            kind: StatusKind::Info,
        }]);
        assert!(!pop_superseded_attempt_row(&mut view));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon_client::DaemonClientEvent;
    use crossterm::event::{KeyCode, KeyModifiers};
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn rendered_text(view: &mut AgentView) -> String {
        view.render_frame(80, 30)
            .iter()
            .flat_map(|line| line.iter().map(|span| span.content.as_str()))
            .collect()
    }

    /// An attach with two pending questions shows the oldest one; a digit
    /// sends its index, the settle shows the next one, and the cancel key
    /// cancels it.
    #[tokio::test]
    async fn pending_user_choices_answer_through_the_daemon() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let socket = dir.path().join("user-choice.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (answers_tx, mut answers_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                write.write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7},\"serverCapabilities\":[\"user_choice\"],\"clientId\":\"mock\"}\n").await.unwrap();
                let mut lines = BufReader::new(read).lines();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let kind = request["command"]["type"].as_str().unwrap().to_string();
                    let data = match kind.as_str() {
                        "attach" => json!({
                            "activeSessionId": "s1", "snapshot": {
                                "activeSessionId": "s1", "summary": {"id": "s1", "cwd": "/tmp"},
                                "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": true, "leafId": "leaf"},
                                "messages": [], "lastEventSequence": 0,
                                "pendingUserChoices": [
                                    {"type": "user_choice_requested", "choiceId": "c1", "question": "First question?", "options": ["red", "blue"], "requestedAtMs": 1},
                                    {"type": "user_choice_requested", "choiceId": "c2", "question": "Second question?", "options": ["yes", "no"], "requestedAtMs": 2},
                                ],
                            }, "replay": {"status": "complete", "toSequence": 0},
                            "lastEventSequence": 0,
                        }),
                        "answer_user_choice" => {
                            answers_tx.send(request["command"].clone()).unwrap();
                            json!({})
                        }
                        _ => json!({}),
                    };
                    let mut reply = serde_json::to_vec(&json!({
                        "type": "response", "id": request["id"], "command": kind,
                        "success": true, "data": data,
                    }))
                    .unwrap();
                    reply.push(b'\n');
                    write.write_all(&reply).await.unwrap();
                }
            });

            let mut options = crate::interactive::tests::options(
                crate::interactive::ModelSelection::default(),
            );
            options.socket_path = socket.clone();
            options.session = crate::interactive::SessionSelection::Attach("s1".to_string());
            let (client, _events) = crate::daemon_client::DaemonClient::connect(&socket)
                .await
                .unwrap();
            let mut session = SessionUi::open(
                client,
                &options,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
                ActivityUpdates {
                    heartbeats: mpsc::unbounded_channel().0,
                    bash: mpsc::unbounded_channel().0,
                    factory: mpsc::unbounded_channel().0,
                    library: mpsc::unbounded_channel().0,
                    commands: mpsc::unbounded_channel().0,
                },
                mpsc::unbounded_channel().0,
            )
            .await
            .unwrap();
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.rebuild_view(&mut view, &crate::session_ui::RebuildKind::Rebind);
            let mut running = true;

            let text = rendered_text(&mut view);
            assert!(text.contains("First question?"));
            assert!(text.contains("2. blue"));
            assert!(!text.contains("Second question?"));

            session
                .handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), &mut view, &mut running)
                .await
                .unwrap();
            let answer = answers_rx.recv().await.unwrap();
            assert_eq!(
                answer,
                json!({"type": "answer_user_choice", "activeSessionId": "s1", "choiceId": "c1", "index": 1})
            );

            session.apply_client_event(
                DaemonClientEvent::SessionEvent {
                    active_session_id: "s1".to_string(),
                    event: json!({"type": "user_choice_settled", "choiceId": "c1", "outcome": "chosen", "index": 1}),
                    meta_sequence: 1,
                },
                &mut view,
            );
            let text = rendered_text(&mut view);
            assert!(!text.contains("First question?"));
            assert!(text.contains("Second question?"));

            session
                .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut view, &mut running)
                .await
                .unwrap();
            let answer = answers_rx.recv().await.unwrap();
            assert_eq!(
                answer,
                json!({"type": "answer_user_choice", "activeSessionId": "s1", "choiceId": "c2", "cancel": true})
            );
            server.abort();
        })
        .await
        .expect("the bounded flow completes");
    }
}
