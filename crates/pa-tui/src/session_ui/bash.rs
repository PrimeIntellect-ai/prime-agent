//! `!`/`!!` user-bash runs with their start/output/end application and
//! flush, the kernel-bash registry, and the bash view.
use super::{
    already_running_warning, key_event_to_id, picker_viewport_rows, AgentView, BashView,
    BashViewAction, ChatEntry, DaemonCommand, Duration, KeyEvent, Map, Overlay, Result, SessionUi,
    StatusKind, Value, UI_REQUEST_TIMEOUT_MS,
};

/// Kernel-bash channel frames: list snapshots refresh the dock and the open view, a landed tail
/// feeds the detail row, background actions surface as an error row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BashActivityUpdate {
    /// `epoch` identifies the list request the response answers; only the
    /// latest issued request's response may land.
    List {
        session: String,
        epoch: u64,
        data: Value,
    },
    Tail {
        session: String,
        activity_id: String,
        generation: u64,
        tail: String,
    },
    Refresh {
        session: String,
    },
    Error {
        session: String,
        message: String,
        activity_id: Option<String>,
        fetch: bool,
        generation: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ResyncBash {
    pub(super) was_running: bool,
    pub(super) snap_running: bool,
    pub(super) snap_streaming: bool,
}

#[derive(Debug, Clone)]
pub(super) struct SideBashRun {
    pub(super) run_id: String,
    input: String,
    seed_transcript: bool,
}

impl SessionUi {
    pub(super) async fn run_chat_bash(
        &mut self,
        text: &str,
        shortcut: &crate::bash_bang::BashShortcut,
        view: &mut AgentView,
    ) -> Result<()> {
        if self.user_bash_running {
            self.note_as(
                &already_running_warning(&self.keybindings),
                StatusKind::Warning,
                view,
            );
            return Ok(());
        }
        if view.side_pane.is_some() && self.active_side_question_id.is_some() {
            view.editor.set_text(text);
            self.note_as(
                "\u{26a0} Wait for the current side question to finish or cancel it first.",
                StatusKind::Warning,
                view,
            );
            return Ok(());
        }
        let side_bash = view.side_pane.is_some().then(|| {
            self.side_bash_counter += 1;
            SideBashRun {
                run_id: format!("side-bash-{}", self.side_bash_counter),
                input: text.to_string(),
                seed_transcript: !shortcut.excluded,
            }
        });
        if side_bash.is_none() {
            self.clear_side_question(true, view);
        }
        view.editor.add_to_history(text);
        self.user_bash_running = true;
        if let Some(telemetry) = self.telemetry.clone() {
            let excluded = shortcut.excluded;
            let side_conversation = side_bash.is_some();
            tokio::spawn(async move {
                telemetry
                    .bash_shortcut_used(excluded, side_conversation)
                    .await;
            });
        }
        let run_id = side_bash.as_ref().map(|run| run.run_id.clone());
        let excluded = shortcut.excluded || side_bash.is_some();
        if let Some(run) = side_bash {
            self.side_bash = Some(run);
        }
        let request = DaemonCommand::ExecuteBash {
            id: None,
            active_session_id: self.active_session_id.clone(),
            command: shortcut.command.clone(),
            exclude_from_context: Some(excluded),
            transient: run_id.is_some().then_some(true),
            run_id: run_id.clone(),
            rest: Map::default(),
        };
        if let Err(error) = self
            .bounded_request(Duration::from_millis(UI_REQUEST_TIMEOUT_MS), request)
            .await
        {
            self.user_bash_running = false;
            if run_id.is_some() && self.side_bash.as_ref().map(|run| run.run_id.clone()) == run_id {
                self.side_bash = None;
            }
            if run_id.is_some() && self.side_bash_discarded == run_id {
                self.side_bash_discarded = None;
            }
            self.error_row(&format!("{error:#}"), view);
        }
        self.dirty = true;
        Ok(())
    }

    pub(super) async fn fetch_bash_activities(&mut self) {
        if !self.kernel_bash_supported() {
            return;
        }
        self.bash_list_epoch += 1;
        let Ok(data) = self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                DaemonCommand::ListKernelBash {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await
        else {
            return;
        };
        self.bash_activities = data;
    }

    pub(crate) fn kernel_bash_supported(&self) -> bool {
        self.client
            .hello()
            .get("serverCapabilities")
            .and_then(Value::as_array)
            .is_some_and(|caps| {
                caps.iter()
                    .any(|cap| cap.as_str() == Some("kernel_bash_activity"))
            })
    }

    pub(crate) fn spawn_bash_activity_refresh(&mut self) {
        if self.session_closed || !self.kernel_bash_supported() {
            return;
        }
        self.bash_list_epoch += 1;
        let epoch = self.bash_list_epoch;
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let session_for_update = active_session_id.clone();
        let tx = self.bash_updates.clone();
        tokio::spawn(async move {
            if let Ok(data) = client
                .request_ok(DaemonCommand::ListKernelBash {
                    id: None,
                    active_session_id,
                    rest: Map::default(),
                })
                .await
            {
                let _ = tx.send(BashActivityUpdate::List {
                    session: session_for_update,
                    epoch,
                    data,
                });
            }
        });
    }

    pub(crate) fn apply_bash_activity(&mut self, update: BashActivityUpdate, view: &mut AgentView) {
        let session = match &update {
            BashActivityUpdate::List { session, .. }
            | BashActivityUpdate::Tail { session, .. }
            | BashActivityUpdate::Refresh { session }
            | BashActivityUpdate::Error { session, .. } => session,
        };
        if session != &self.active_session_id {
            return;
        }
        match update {
            BashActivityUpdate::List { epoch, data, .. } => {
                if self.session_closed || epoch != self.bash_list_epoch {
                    return;
                }
                if self.bash_activities == data {
                    return;
                }
                let rows_settled =
                    crate::bash_view::registry_rows_moved(&self.bash_activities, &data);
                self.bash_activities = data;
                if rows_settled {
                    if let Some(Overlay::Bash(bash_view)) = view.overlay.as_mut() {
                        bash_view.clear_error();
                    }
                }
                self.update_subagent_summary(view);
            }
            BashActivityUpdate::Tail {
                activity_id,
                tail,
                generation,
                ..
            } => {
                if let Some(Overlay::Bash(bash_view)) = view.overlay.as_mut() {
                    bash_view.set_output(&activity_id, &tail, generation);
                }
            }
            BashActivityUpdate::Error {
                message,
                activity_id,
                fetch,
                generation,
                ..
            } => match view.overlay.as_mut() {
                Some(Overlay::Bash(bash_view))
                    if activity_id
                        .as_ref()
                        .is_none_or(|id| bash_view.detail_id().as_deref() == Some(id)) =>
                {
                    bash_view.set_error(message, fetch, generation);
                }
                _ => self.error_row(&message, view),
            },
            BashActivityUpdate::Refresh { .. } => {
                self.spawn_bash_activity_refresh();
                return;
            }
        }
        self.dirty = true;
    }

    pub(super) fn open_bash_view(&mut self, view: &mut AgentView) {
        self.spawn_bash_activity_refresh();
        view.overlay = Some(Overlay::Bash(BashView::new(
            crate::bash_view::parse_bash_activities(&self.bash_activities),
            picker_viewport_rows(view.terminal_rows()),
        )));
        self.subagents_focused = false;
        self.update_subagent_summary(view);
        self.dirty = true;
    }

    fn spawn_bash_tail_fetch(&self, activity_id: String, generation: u64, lines: u32) {
        let client = self.client.clone();
        let session = self.active_session_id.clone();
        let tx = self.bash_updates.clone();
        tokio::spawn(async move {
            let response_id = activity_id.clone();
            let result = client
                .request_ok(DaemonCommand::TailKernelBash {
                    id: None,
                    active_session_id: session.clone(),
                    activity_id,
                    lines: Some(lines),
                    rest: Map::default(),
                })
                .await;
            match result {
                Ok(data) => {
                    if let Some(tail) = data.get("tail").and_then(Value::as_str) {
                        let _ = tx.send(BashActivityUpdate::Tail {
                            session,
                            activity_id: response_id,
                            generation,
                            tail: tail.to_string(),
                        });
                    }
                }
                Err(error) => {
                    let _ = tx.send(BashActivityUpdate::Error {
                        session,
                        message: format!("Bash output: {error:#}"),
                        activity_id: Some(response_id),
                        fetch: true,
                        generation: Some(generation),
                    });
                }
            }
        });
    }

    pub(super) fn handle_bash_view_key(
        &mut self,
        key: KeyEvent,
        view: &mut AgentView,
    ) -> Result<()> {
        let Some(id) = key_event_to_id(&key) else {
            return Ok(());
        };
        let action = match view.overlay.as_mut() {
            Some(Overlay::Bash(bash_view)) => {
                Some(bash_view.handle_key(&id, view.editor.keybindings()))
            }
            _ => None,
        };
        match action {
            Some(BashViewAction::Close) => {
                view.overlay = None;
                if !self.close_panel_to_agents_view() {
                    self.focus_activity_dock(view);
                }
            }
            Some(BashViewAction::OpenDetail { id, generation }) => {
                self.spawn_bash_tail_fetch(id, generation, crate::bash_view::FIRST_TAIL_LINES);
            }
            Some(BashViewAction::LoadMore {
                id,
                generation,
                lines,
            }) => {
                self.spawn_bash_tail_fetch(id, generation, lines);
            }
            Some(BashViewAction::Kill { id }) => {
                let client = self.client.clone();
                let session = self.active_session_id.clone();
                let tx = self.bash_updates.clone();
                tokio::spawn(async move {
                    let error_id = id.clone();
                    let result = client
                        .request_ok(DaemonCommand::KillKernelBash {
                            id: None,
                            active_session_id: session.clone(),
                            activity_id: id,
                            rest: Map::default(),
                        })
                        .await;
                    match result {
                        Ok(_) => {
                            let _ = tx.send(BashActivityUpdate::Refresh { session });
                        }
                        Err(error) => {
                            let _ = tx.send(BashActivityUpdate::Error {
                                session,
                                message: format!("Could not kill bash command: {error:#}"),
                                activity_id: Some(error_id),
                                fetch: false,
                                generation: None,
                            });
                        }
                    }
                });
            }
            Some(BashViewAction::None) | None => {}
        }
        self.dirty = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_bash_start(
        &mut self,
        command: &str,
        exclude_from_context: bool,
        transient: bool,
        run_id: Option<&str>,
        view: &mut AgentView,
    ) {
        self.user_bash_running = true;
        if let Some(discarded) = self.side_bash_discarded.clone() {
            if run_id == Some(discarded.as_str()) {
                self.abort_user_bash();
                return;
            }
            self.side_bash_discarded = None;
        }
        let own_side_bash = self
            .side_bash
            .as_ref()
            .is_some_and(|run| run_id == Some(run.run_id.as_str()));
        if transient && !own_side_bash {
            return;
        }
        if own_side_bash && view.side_pane.is_some() {
            if let Some(pane) = view.side_pane.as_mut() {
                pane.bash = Some(crate::side_question::PaneBash::new_running(
                    command,
                    exclude_from_context,
                ));
            }
            self.user_bash_card = None;
            self.user_bash_started_at = None;
            return;
        }
        self.user_bash_counter += 1;
        let id = format!("user-bash-{}", self.user_bash_counter);
        let mut card =
            crate::bash_card::BashExecutionCard::new_running(&id, command, exclude_from_context);
        card.suppress_leading_space = matches!(view.chat.last(), Some(ChatEntry::AgentMessage(_)));
        if self.turn_active {
            view.pending_bash.push(card);
        } else {
            view.push_entry(ChatEntry::BashExecution(Box::new(card)));
        }
        self.user_bash_card = Some(id);
        self.user_bash_started_at = Some(std::time::Instant::now());
    }

    pub(super) fn apply_bash_output(&mut self, chunk: &str, view: &mut AgentView) {
        if self.side_bash_discarded.is_some() {
            return;
        }
        if let Some(pane) = view.side_pane.as_mut() {
            if let Some(bash) = pane.bash.as_mut() {
                if bash.running {
                    bash.output.push_str(chunk);
                    return;
                }
            }
        }
        let Some(card_id) = self.user_bash_card.clone() else {
            return;
        };
        if let Some(card) = view.pending_bash.iter_mut().find(|card| card.id == card_id) {
            card.append_output(chunk);
        } else if let Some(index) = view
            .chat
            .iter()
            .position(|entry| matches!(entry, ChatEntry::BashExecution(card) if card.id == card_id))
        {
            view.prepare_entry_mutation(index);
            if let Some(ChatEntry::BashExecution(card)) = view.chat.get_mut(index) {
                card.append_output(chunk);
            }
            view.mark_entry_stale(index);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_bash_end(
        &mut self,
        exit_code: Option<i64>,
        cancelled: bool,
        truncated: bool,
        full_output_path: Option<String>,
        error_message: Option<String>,
        transient: bool,
        run_id: Option<&str>,
        view: &mut AgentView,
    ) {
        self.user_bash_running = false;
        if let Some(discarded) = self.side_bash_discarded.clone() {
            if run_id == Some(discarded.as_str()) {
                self.side_bash_discarded = None;
                self.user_bash_card = None;
                return;
            }
        }
        if let Some(run) = self.side_bash.take() {
            let own_run = run_id == Some(run.run_id.as_str());
            let pane_mounted = view
                .side_pane
                .as_ref()
                .is_some_and(|pane| pane.bash.is_some());
            if own_run && pane_mounted {
                let pane = view.side_pane.as_mut().expect("checked");
                if let Some(bash) = pane.bash.as_mut() {
                    bash.running = false;
                    bash.exit_code = exit_code;
                    bash.cancelled = cancelled;
                    bash.truncated = truncated;
                    bash.full_output_path.clone_from(&full_output_path);
                    bash.error_message.clone_from(&error_message);
                }
                if run.seed_transcript && !cancelled && error_message.is_none() {
                    let raw = pane
                        .bash
                        .as_ref()
                        .map(|bash| bash.output.clone())
                        .unwrap_or_default();
                    let (tail, tail_truncated) = crate::bash_bang::truncate_tail(&raw);
                    let output = tail.trim_end_matches('\n').to_string();
                    let answer = crate::bash_bang::bash_output_to_text(
                        &output,
                        exit_code,
                        truncated || tail_truncated,
                        full_output_path.as_deref(),
                    );
                    pane.extra_seeds.push((run.input, answer));
                }
            }
        }
        let started_at = self.user_bash_started_at.take();
        if let Some(card_id) = self.user_bash_card.take() {
            let mut settled = false;
            if let Some(index) = view.chat.iter().position(
                |entry| matches!(entry, ChatEntry::BashExecution(card) if card.id == card_id),
            ) {
                view.prepare_entry_mutation(index);
                if let Some(ChatEntry::BashExecution(card)) = view.chat.get_mut(index) {
                    match &error_message {
                        Some(message) => card.set_failed(message),
                        None => card.set_complete(
                            exit_code,
                            cancelled,
                            truncated,
                            full_output_path.clone(),
                        ),
                    }
                }
                view.mark_entry_stale(index);
                settled = true;
            }
            if !settled {
                if let Some(card) = view.pending_bash.iter_mut().find(|card| card.id == card_id) {
                    match &error_message {
                        Some(message) => card.set_failed(message),
                        None => {
                            card.set_complete(exit_code, cancelled, truncated, full_output_path);
                        }
                    }
                }
            }
            self.track_bash_bang_executed(
                started_at,
                exit_code,
                cancelled,
                error_message.as_deref(),
            );
        } else if let Some(message) = error_message {
            if !transient {
                self.error_row(&format!("Bash command failed: {message}"), view);
            }
        }
    }

    pub(super) fn flush_pending_bash(view: &mut AgentView) {
        let pending = std::mem::take(&mut view.pending_bash);
        for card in pending {
            view.push_entry(ChatEntry::BashExecution(Box::new(card)));
        }
    }

    fn track_bash_bang_executed(
        &self,
        started_at: Option<std::time::Instant>,
        exit_code: Option<i64>,
        cancelled: bool,
        error_message: Option<&str>,
    ) {
        let Some(telemetry) = self.telemetry.clone() else {
            return;
        };
        let duration_bucket = match started_at {
            Some(start) => {
                let secs = start.elapsed().as_secs();
                match secs {
                    0..=4 => "lt_5s",
                    5..=29 => "5_to_30s",
                    _ => "30s_plus",
                }
            }
            None => "unknown",
        };
        let exit_class = if cancelled {
            "cancelled"
        } else if error_message.is_some() {
            "failed"
        } else {
            match exit_code {
                Some(code) if code != 0 => "nonzero",
                Some(_) => "zero",
                None => "unknown",
            }
        };
        tokio::spawn(async move {
            telemetry
                .bash_bang_executed(duration_bucket, exit_class)
                .await;
        });
    }

    pub(super) fn abort_user_bash(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let notes = self.notes.clone();
        tokio::spawn(async move {
            if let Err(error) = client
                .request_ok(DaemonCommand::AbortBash {
                    id: None,
                    active_session_id,
                    rest: Map::default(),
                })
                .await
            {
                let _ = notes.send(format!("the bash abort failed: {error:#}"));
            }
        });
    }
}

#[cfg(test)]
mod bash_bang_tests {
    use super::already_running_warning;
    use crate::keybindings::KeybindingsManager;

    #[test]
    fn the_running_guard_names_the_clear_key() {
        let warning = already_running_warning(&KeybindingsManager::new());
        assert!(
            warning.starts_with("\u{26a0} A bash command is already running. Press ")
                && warning.ends_with(" to cancel it first."),
            "the guard sentence matches TS: {warning}"
        );
        assert!(warning.contains("Ctrl+C"));
    }
}
