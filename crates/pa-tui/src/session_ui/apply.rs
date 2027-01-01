//! The streamed-event pump: client events, turn updates, assistant/tool
//! rows, compaction aborts, and the telemetry seams.
use super::{
    assistant_message_parts, event_to_update, pop_superseded_attempt_row, AgentView, ChatEntry,
    CompactionReason, CompactionState, DaemonClientEvent, DaemonCommand, Map, MessageBlock, Result,
    RetryState, RunEvent, RunState, SessionUi, StatusKind, ToolResultView, TurnUpdate, Value,
};
use crate::interactive::reconnect::{ConnectionEffect, ConnectionEvent};
use tokio::sync::mpsc;

/// One backgrounded compaction-abort outcome: a failed abort surfaces as
/// the transcript note and clears the stuck compaction loader locally.
pub(crate) struct CompactionAbortNote {
    pub(crate) active_session_id: String,
    /// The loader generation the abort addressed: an outcome applies only to that
    /// `compaction_start`; a newer run's loader is never cleared by a stale one.
    pub(crate) compaction_generation: u64,
    pub(crate) outcome: Result<(), String>,
}

impl SessionUi {
    pub(crate) async fn after_client_events(&mut self, view: &mut AgentView, was_active: bool) {
        let compaction_settled = std::mem::take(&mut self.compaction_settled);
        if compaction_settled || (was_active && !self.run_busy()) {
            self.refresh_stats().await;
            self.rebuild_tray(view);
        }
        if let Some(current) = self.pending_rebind.take() {
            match self
                .attach_session(&current, crate::session_ui::DockFold::FirstFrame)
                .await
            {
                Ok(()) => self.rebuild_view(view, &crate::session_ui::RebuildKind::Rebind),
                Err(error) => self.note(&format!("session rebind failed: {error:#}"), view),
            }
        }
    }

    pub(crate) async fn apply_queued_update_outcome(
        &mut self,
        events: &mut Option<mpsc::UnboundedReceiver<DaemonClientEvent>>,
        view: &mut AgentView,
        was_active: bool,
        outcome: super::UpdateNote,
    ) -> Result<()> {
        let mut was_active = was_active;
        loop {
            while let Some(Ok(event)) = events.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
                self.apply_client_event(event, view);
            }
            if !(self.compaction_settled
                || (was_active && !self.run_busy())
                || self.pending_rebind.is_some())
            {
                break;
            }
            self.after_client_events(view, was_active).await;
            was_active = self.run_busy();
        }
        self.apply_update_note(outcome, view)
    }

    /// Apply one connection event and show its row; the effect tells the run loop what to do next.
    pub(crate) fn connection_event(
        &mut self,
        event: ConnectionEvent,
        view: &mut AgentView,
    ) -> ConnectionEffect {
        let update_notice = matches!(&event, ConnectionEvent::UpdateNotice);
        let update_tick = matches!(
            &event,
            ConnectionEvent::Tick | ConnectionEvent::AttemptLanded
        );
        let update_recovery = self.connection.update_recovering();
        let before = std::mem::discriminant(&self.connection);
        let effect = self.connection.on(event);
        if update_notice {
            self.transition_update_progress(
                view,
                crate::update_progress::UpdateProgressEvent::DaemonClosing,
            );
        } else if update_tick && update_recovery {
            match &effect {
                ConnectionEffect::Connect { .. } => self.transition_update_progress(
                    view,
                    crate::update_progress::UpdateProgressEvent::Reconnecting,
                ),
                ConnectionEffect::Exit { .. } => self.transition_update_progress(
                    view,
                    crate::update_progress::UpdateProgressEvent::RecoveryExpired,
                ),
                _ => {}
            }
        }
        match &effect {
            ConnectionEffect::Note(text) | ConnectionEffect::Exit { note: text, .. } => {
                self.note(text, view);
            }
            ConnectionEffect::Info(text) => self.note_as(text, StatusKind::Info, view),
            ConnectionEffect::Warning(text) => self.note_as(text, StatusKind::Warning, view),
            ConnectionEffect::ErrorRow(text) => self.error_row(text, view),
            ConnectionEffect::None
            | ConnectionEffect::Connect { .. }
            | ConnectionEffect::Attach(_) => {}
        }
        if let ConnectionEffect::Exit { reason, .. } = &effect {
            self.exit_reason = reason;
        }
        if before != std::mem::discriminant(&self.connection)
            || !matches!(
                effect,
                ConnectionEffect::None
                    | ConnectionEffect::Connect { .. }
                    | ConnectionEffect::Attach(_)
            )
        {
            self.dirty = true;
        }
        effect
    }

    fn transition_update_progress(
        &mut self,
        view: &mut AgentView,
        event: crate::update_progress::UpdateProgressEvent,
    ) {
        let transition = view
            .transition_update_progress(event)
            .expect("the update progress event must be legal for its current state");
        self.dirty |= transition.changed;
        if let Some(outcome) = transition.settled {
            self.emit_update_note(outcome, view);
        }
    }

    /// Abort the active turn off the UI loop: with the schema-29 capability the daemon aborts the
    /// run and the queue keeps flowing behind the settled turn; otherwise the plain abort.
    fn abort_turn(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let notes = self.notes.clone();
        tokio::spawn(async move {
            let mut result = if client.supports_server_capability("abort_and_send_queued") {
                client
                    .request_ok(DaemonCommand::AbortAndSendQueued {
                        id: None,
                        active_session_id: active_session_id.clone(),
                        rest: Map::default(),
                    })
                    .await
            } else {
                client
                    .request_ok(DaemonCommand::Abort {
                        id: None,
                        active_session_id: active_session_id.clone(),
                        scope: None,
                        rest: Map::default(),
                    })
                    .await
            };
            // A daemon that rejects the command gets the plain abort too.
            if matches!(&result, Err(error) if error.to_string().contains("abort_and_send_queued"))
            {
                result = client
                    .request_ok(DaemonCommand::Abort {
                        id: None,
                        active_session_id,
                        scope: None,
                        rest: Map::default(),
                    })
                    .await;
            }
            if let Err(error) = result {
                let _ = notes.send(format!("the abort failed: {error:#}"));
            }
        });
    }

    /// Cancel the in-flight compaction off the UI loop; the request never
    /// blocks key handling.
    fn abort_compaction(&self, compaction_generation: u64) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let abort_notes = self.compaction_abort_notes.clone();
        tokio::spawn(async move {
            // Via the supervisor even when a direct link serves the session: the direct link IS the
            // wedged worker in the case the supervisor's abort arm exists for.
            let result = client
                .request_ok_via_supervisor(DaemonCommand::AbortCompaction {
                    id: None,
                    active_session_id: active_session_id.clone(),
                    rest: Map::default(),
                })
                .await;
            if let Err(error) = result {
                let _ = abort_notes.send(CompactionAbortNote {
                    active_session_id,
                    compaction_generation,
                    outcome: Err(format!("{error:#}")),
                });
            }
        });
    }

    /// Apply one backgrounded compaction-abort outcome: the failed note
    /// surfaces as a transcript row and the compaction loader clears.
    pub(crate) fn apply_compaction_abort_outcome(
        &mut self,
        note: CompactionAbortNote,
        view: &mut AgentView,
    ) {
        if note.active_session_id != self.active_session_id
            || note.compaction_generation != view.compaction_generation
        {
            return;
        }
        if let Err(error) = note.outcome {
            self.note(&format!("the compaction abort failed: {error:#}"), view);
            view.compaction = None;
        }
    }

    pub(crate) fn apply_background_note(&mut self, text: &str, view: &mut AgentView) {
        self.note(text, view);
    }

    /// Report the first scroll action of the run (`tui_scroll_count`),
    /// fire-and-forget so the keypress never waits on the telemetry flush.
    pub(super) fn track_scroll(&mut self, action: &'static str, resumed_following: bool) {
        if self.scroll_adoption_emitted {
            return;
        }
        self.scroll_adoption_emitted = true;
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.scroll_used(action, resumed_following).await;
            });
        }
    }

    /// Report the run's first selection copy (`tui selection used`),
    /// fire-and-forget. `lines` is the copied text's line count.
    pub(super) fn track_selection(&mut self, lines: usize) {
        if self.selection_adoption_emitted {
            return;
        }
        self.selection_adoption_emitted = true;
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.selection_used(lines).await;
            });
        }
    }

    /// The run's first click-driven interaction (`tui click used`).
    pub(crate) fn track_click(&mut self, surface: &'static str) {
        if self.click_adoption_emitted {
            return;
        }
        self.click_adoption_emitted = true;
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.click_used(surface).await;
            });
        }
    }

    /// Take a pending `app.suspend` request: the interactive loop owns the
    /// renderer that hands the terminal over.
    pub(crate) fn take_suspend_request(&mut self) -> bool {
        std::mem::take(&mut self.suspend_requested)
    }

    /// Take a pending `app.editor.external` request: the interactive loop
    /// performs the editor child's terminal handoff.
    pub(crate) fn take_external_editor_request(&mut self) -> Option<String> {
        self.external_editor_request.take()
    }

    /// Report the run's first suspend cycle (`tui suspend used`),
    /// fire-and-forget. `outcome` is `resumed` or `failed`.
    pub(crate) fn track_suspend_used(&mut self, outcome: &'static str) {
        if self.suspend_adoption_emitted {
            return;
        }
        self.suspend_adoption_emitted = true;
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.suspend_used(outcome).await;
            });
        }
    }

    /// Report a builtin command submission (`agent command used`),
    /// fire-and-forget like the scroll event: the command's handling never
    /// waits on the telemetry flush.
    pub(super) fn track_command_used(&mut self, command: &'static str) {
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.command_used(command).await;
            });
        }
    }

    /// Report a feature attempt's observed outcome (`agent feature
    /// outcome`), fire-and-forget.
    pub(super) fn track_feature_outcome(
        &mut self,
        feature: &'static str,
        outcome: &'static str,
        duration_ms: Option<u64>,
    ) {
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry
                    .feature_outcome(feature, outcome, duration_ms)
                    .await;
            });
        }
    }

    pub(crate) fn apply_client_event(&mut self, event: DaemonClientEvent, view: &mut AgentView) {
        match event {
            DaemonClientEvent::SessionEvent {
                active_session_id,
                event,
                meta_sequence,
            } => {
                if active_session_id != self.active_session_id {
                    return;
                }
                // The run's stash keys the LATEST sequence the worker has reported: a turn during
                // this run advances it, so the re-entry matches the post-turn value the next attach
                // reports. Monotonic max: a replayed event never lowers it.
                if meta_sequence > self.last_event_sequence {
                    self.last_event_sequence = meta_sequence;
                }
                if let Some(update) = event_to_update(&event) {
                    self.apply_update(update, view);
                }
            }
            DaemonClientEvent::SideQuestionEvent {
                active_session_id,
                event,
            } => {
                if active_session_id == self.active_session_id {
                    self.apply_side_question_event(&event, view);
                }
            }
            DaemonClientEvent::SessionClosed {
                active_session_id,
                reason,
            } => {
                if active_session_id == self.active_session_id {
                    if self.session_closed {
                        return;
                    }
                    self.apply_run_event(RunEvent::Ended, view);
                    self.outcome_after_compaction = None;
                    view.retry = None;
                    view.compaction = None;
                    // The closed session cannot run again: its remembered
                    // settle owes the dead surface nothing.
                    self.settled = None;
                    self.session_closed = true;
                    if matches!(
                        self.connection,
                        crate::interactive::reconnect::Connection::SessionPlane(_)
                    ) {
                        self.connection = crate::interactive::reconnect::Connection::Connected;
                    }
                    self.factory_list_epoch += 1;
                    self.library_overview_epoch += 1;
                    self.bash_activities = serde_json::json!({"activities": []});
                    self.factory_graph = serde_json::json!({"runs": []});
                    if let Some(factory_view) = view.run_page_mut() {
                        factory_view.apply_runs(Vec::new());
                    }
                    // The factory page keeps its all-session rows: its
                    // cache is not the closed session's scoped graph, so
                    // only the epoch retires an in-flight reply.
                    self.update_subagent_summary(view);
                    match reason.as_str() {
                        "shutdown" => self.error_row(
                            "The Prime Agent daemon shut down while this window was attached. The session transcript remains saved; restart Prime Agent and reopen it from Agents View.",
                            view,
                        ),
                        "replaced" => self.error_row(
                            "The daemon replaced this agent session with another session. Reopen the current session from Agents View.",
                            view,
                        ),
                        "killed" => self.error_row(
                            "The daemon stopped this agent session. Its transcript remains saved and can be reopened from Agents View.",
                            view,
                        ),
                        _ => self.note(&format!("session closed ({reason})"), view),
                    }
                }
            }
            DaemonClientEvent::DirectLinkLost { active_session_id } => {
                // A direct-transport loss is never itself a session loss — the session re-attaches
                // through the supervisor; only an open active session arms it.
                if active_session_id == self.active_session_id && !self.session_closed {
                    self.connection_event(
                        ConnectionEvent::DirectLinkLost { active_session_id },
                        view,
                    );
                }
            }
            DaemonClientEvent::DaemonClosing { reason, update } => {
                if update.is_some() {
                    self.connection_event(ConnectionEvent::UpdateNotice, view);
                } else {
                    self.note(&format!("the daemon is shutting down ({reason})"), view);
                    // The announcement is what arms the shutdown recovery: a bare session stop
                    // without it stays stopped.
                    if reason == "shutdown" {
                        self.connection_event(ConnectionEvent::ShutdownNotice, view);
                    }
                }
            }
            // The roster push keeps the subagent summary counts live.
            DaemonClientEvent::RosterUpdate {
                changed,
                removed,
                resync,
            } => {
                self.apply_roster_update(changed, removed, resync);
                self.update_subagent_summary(view);
                self.dirty = true;
            }
            // A heartbeat catalog change anywhere in the daemon: the scoped catalog refreshes in
            // the background — the dock's counts follow even with the view closed.
            DaemonClientEvent::HeartbeatsChanged => {
                self.spawn_heartbeat_refresh();
            }
            // A background daemon-side catalog refresh changed the served snapshot (Rust-only
            // no-stall picker-open extension): clients re-fetch instantly from the warm caches.
            DaemonClientEvent::ModelCatalogChanged => {
                self.spawn_model_catalog_refresh();
            }
            // A worker replacement superseded the id this client holds: the loop
            // re-attaches to the session's current id (silent rebind, no banner).
            DaemonClientEvent::SessionBinding {
                previous_active_session_id,
                active_session_id,
            } => {
                if previous_active_session_id == self.active_session_id
                    && !active_session_id.is_empty()
                    && active_session_id != self.active_session_id
                {
                    self.pending_rebind = Some(active_session_id);
                }
            }
            DaemonClientEvent::SessionListItem { .. }
            | DaemonClientEvent::SessionListProgress { .. } => {}
        }
    }

    pub(super) fn apply_update(&mut self, update: TurnUpdate, view: &mut AgentView) {
        match update {
            TurnUpdate::TurnStarted => {
                let opening_run = self.run_state != RunState::Running;
                self.apply_run_event(RunEvent::Started, view);
                if opening_run {
                    self.run_outcome = crate::program_status::Status::Done;
                }
                self.settled = None;
                self.turn_error_shown = false;
                // A new turn also settles leftovers from a lost turn-end frame.
                crate::snapshot::settle_pending_tool_cards(
                    view,
                    &mut self.pending_tools,
                    &mut self.aborted_tools,
                    "the turn ended before this call returned",
                );
                self.aborted_tools.clear();
            }
            TurnUpdate::UserMessage(text) => {
                match crate::custom_message::skill_invocation_entries(&text) {
                    Some(entries) => {
                        for entry in entries {
                            view.push_entry(entry);
                        }
                    }
                    None => view.push_entry(ChatEntry::User { text }),
                }
            }
            // The other-client arm of a display-name move (`/name` sets it locally).
            TurnUpdate::SessionInfoChanged { name } => {
                self.session_name = name;
                view.chrome.chat_name = self.session_display();
                self.dirty = true;
            }
            // Keep the local tier state current; `/fast` reads it.
            TurnUpdate::ServiceTierChanged { tier } => {
                self.service_tier = Some(tier);
                view.chrome.service_tier.clone_from(&self.service_tier);
                self.dirty = true;
            }
            TurnUpdate::CustomRow(entry) => {
                view.push_entry(entry);
            }
            TurnUpdate::AssistantMessage {
                message,
                streaming,
                stream_event,
            } => {
                self.apply_assistant_message(&message, streaming, stream_event.as_ref(), view);
            }
            TurnUpdate::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                // The failed frame's sweep owns the call: the run's late tool frames land
                // on nothing. A start outside a live turn is one of those late
                // frames — it would allocate a fresh card whose timer then
                // reticks the settled id on this run's paints, so it lands
                // on nothing too.
                if !self.aborted_tools.contains(&tool_call_id) && self.run_started() {
                    crate::snapshot::apply_tool_execution_start(
                        view,
                        &tool_call_id,
                        &tool_name,
                        args,
                    );
                    // Re-register the call in the pending map (a card may predate a
                    // pending-state reset or arrive without its own streamed frame).
                    self.pending_tools.insert(tool_call_id.clone());
                    Self::set_working_activity("Executing", false, view);
                    self.track_live_tool_timer();
                }
            }
            TurnUpdate::ToolExecutionUpdate {
                tool_call_id,
                partial,
            } => {
                // A `starting` partial (python-kernel bootstrap) owns the loader note; other
                // updates leave any current note alone. The note rides the landed-result gate so an
                // aborted card's late frames cannot clobber the delivered turn's loader.
                let loader_message = crate::snapshot::working_message_from_update(&partial);
                if self.apply_tool_result(&tool_call_id, &partial, false, true, view) {
                    if let (Some(message), Some(working)) = (loader_message, view.working.as_mut())
                    {
                        working.message = Some(message);
                    }
                }
            }
            TurnUpdate::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
            } => {
                // The landed-result gate keeps the loader safe: a late end frame from the aborted
                // run must not rewrite the new turn's activity label or clear its loader note.
                if self.apply_tool_result(&tool_call_id, &result, is_error, false, view) {
                    Self::set_working_activity("Waiting", false, view);
                    if let Some(working) = &mut view.working {
                        working.message = None;
                    }
                }
            }
            TurnUpdate::TurnEnded {
                error,
                run_failed,
                aborted,
            } => {
                // One LLM turn ended; the run, and with it the busy state, lasts until
                // `agent_end` (#3998). The OSC outcome tracks the run separately below.
                self.streaming_index = None;
                // An aborted settle ends the run (the abort fallback frame
                // has no agent_end); a failed step leaves the run open for
                // its agent_end, which a pending retry follows first.
                if aborted {
                    self.apply_run_event(RunEvent::Ended, view);
                    self.settled = None;
                } else if run_failed {
                    self.run_outcome = crate::program_status::Status::Error;
                }
                view.retry = None;
                crate::snapshot::settle_pending_tool_cards(
                    view,
                    &mut self.pending_tools,
                    &mut self.aborted_tools,
                    "the turn ended before this call returned",
                );
                self.aborted_tools.clear();
                // A provider failure already surfaced through the failed assistant message
                // or the retry-exhausted banner; the turn result error is only a backstop.
                if let (Some(error), false) = (error, self.turn_error_shown) {
                    view.push_entry(ChatEntry::Status {
                        text: format!("turn failed: {error}"),
                        kind: StatusKind::Warning,
                    });
                }
            }
            TurnUpdate::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
                reason,
            } => {
                // The retry countdown loader replaces the working loader until the loop settles; a
                // backup reason names the backup provider (no countdown). SANCTIONED DIVERGENCE
                // (operator ruling 2026-09-23): the just-failed attempt's error row leaves the chat
                // — the transient loader line is the ONE error shown while the episode runs, and
                // the durable outcome row replaces it at the settle.
                pop_superseded_attempt_row(view);
                view.retry = Some(RetryState {
                    attempt,
                    max_attempts,
                    ends_at: std::time::Instant::now() + std::time::Duration::from_millis(delay_ms),
                    error_message,
                    reason,
                });
            }
            TurnUpdate::AutoRetryEnd {
                aborted,
                success: _,
                attempt: _,
                final_error,
                restored_model,
            } => {
                view.retry = None;
                // A cancelled retry rests idle, whether it cancels the
                // countdown or the failed attempt before its agent_end.
                if aborted {
                    self.run_outcome = crate::program_status::Status::Idle;
                    self.settled = None;
                }
                if final_error.is_some() {
                    self.turn_error_shown = true;
                    // The give-up's final attempt is superseded by the ONE terminal line.
                    pop_superseded_attempt_row(view);
                }
                // A settled switch restores the primary provider.
                if let Some(restored_model) = restored_model {
                    view.push_entry(ChatEntry::Status {
                        text: format!("Primary provider recovered — back on {restored_model}"),
                        kind: StatusKind::Info,
                    });
                }
            }
            TurnUpdate::CompactionStart {
                reason,
                custom_instructions,
            } => {
                // The compaction loader replaces the working loader; the generation bump retires
                // every in-flight abort outcome from an earlier run's loader.
                view.compaction_generation += 1;
                view.compaction = Some(CompactionState {
                    reason: CompactionReason::parse(&reason),
                    custom_instructions,
                    // A fresh run starts with an empty live summary: a replayed
                    // `compaction_start` after a re-attach drops the old partial text too.
                    summary: String::new(),
                });
            }
            TurnUpdate::CompactionSummaryDelta { delta } => {
                // One streamed chunk of the summary: append onto the live loader's state. A delta
                // without a live loader (late attach, stale frame) drops — the settling end still
                // carries the full summary.
                if let Some(compaction) = view.compaction.as_mut() {
                    compaction.summary.push_str(&delta);
                }
            }
            TurnUpdate::CompactionEnd {
                reason,
                result,
                custom_instructions,
                aborted,
                error_message,
                error_severity,
                will_retry,
            } => {
                view.compaction = None;
                // The overflow recovery's end decides the run it held open:
                // a re-issued turn reports for itself, a cancelled recovery
                // rests idle, a failed or skipped one settles the outcome.
                if let Some(outcome) = self.outcome_after_compaction.take() {
                    if will_retry {
                        // The recovery re-issues the failed turn: the program stays working
                        // until that run's own frames arrive, never resting idle in between.
                        self.apply_run_event(RunEvent::Submitted, view);
                    } else {
                        self.settled = (!aborted).then_some(outcome);
                    }
                }
                if let Some(result) = result {
                    // The display transcript keeps every row: the summary appends at the
                    // compaction's own position.
                    view.push_entry(ChatEntry::CompactionSummary {
                        summary: result
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        tokens_before: result
                            .get("tokensBefore")
                            .and_then(Value::as_u64)
                            .unwrap_or_default(),
                        custom_instructions,
                    });
                    // Pre-compaction context usage is stale; hide the tray gauge
                    // until the next real provider usage arrives (preserving
                    // `self.context_window`).
                    self.context = None;
                    view.chrome.context = None;
                    self.dirty = true;
                    self.compaction_settled = true;
                } else if reason == "manual" {
                    // Aborts and error messages surface only for user-issued compactions.
                    if aborted {
                        view.push_entry(ChatEntry::Status {
                            text: "\u{26a0} Error: Compaction cancelled".to_string(),
                            kind: StatusKind::Error,
                        });
                    } else if let Some(message) = error_message {
                        if error_severity.as_deref() == Some("warning") {
                            view.push_entry(ChatEntry::Status {
                                text: format!("\u{26a0} {message}"),
                                kind: StatusKind::Warning,
                            });
                        } else {
                            view.push_entry(ChatEntry::Status {
                                text: format!("\u{26a0} Error: {message}"),
                                kind: StatusKind::Error,
                            });
                        }
                    }
                }
            }
            TurnUpdate::Idle { aborted } => {
                // A pending retry defers the outcome settle past the run's end
                // and outlives it: the daemon holds the failed attempt's
                // `agent_end` until after `auto_retry_start`, so a countdown
                // held here is the next attempt's, never a stale one (the
                // loop's own frames close it).
                let retry_pending = view.retry.is_some();
                let run_was_open = self.run_state == RunState::Running;
                self.end_run(view);
                // The run's end settles its outcome. An abort between steps
                // and tools keeps the original toolUse turn_end, so only the
                // marker tells it apart. A failed attempt whose retry is
                // pending rests working on the countdown instead, and one
                // whose overflow recovery compaction runs leaves the outcome
                // to that compaction's end.
                if run_was_open {
                    self.settled = None;
                    if !aborted {
                        if view.compaction.is_some() {
                            self.outcome_after_compaction = Some(self.run_outcome);
                        } else if !retry_pending {
                            self.settled = Some(self.run_outcome);
                        }
                    }
                }
            }
            TurnUpdate::GoalUpdate(goal) => {
                self.apply_goal_update(goal, view);
            }
            TurnUpdate::BashStart {
                command,
                exclude_from_context,
                transient,
                run_id,
            } => {
                self.apply_bash_start(
                    &command,
                    exclude_from_context,
                    transient,
                    run_id.as_deref(),
                    view,
                );
            }
            TurnUpdate::BashOutput { chunk } => {
                self.apply_bash_output(&chunk, view);
            }
            TurnUpdate::BashEnd {
                exit_code,
                cancelled,
                truncated,
                full_output_path,
                error_message,
                transient,
                run_id,
            } => {
                self.apply_bash_end(
                    exit_code,
                    cancelled,
                    truncated,
                    full_output_path,
                    error_message,
                    transient,
                    run_id.as_deref(),
                    view,
                );
            }
            TurnUpdate::QueueUpdated {
                steering,
                follow_ups,
                starting,
                rlm_child_status,
                inbox_notice,
                injected_prompts,
                suspended,
            } => {
                view.queued = crate::queued::QueuedMessages {
                    steering,
                    follow_ups,
                    starting,
                    rlm_child_status,
                    inbox_notice,
                    injected_prompts,
                    suspended,
                };
                // A queue change under an active browse reconciles the selection: the cursor
                // survives only when the addressed item is unchanged; a stale selection drops.
                if let Some(selected) = self.queue_selection.selected() {
                    let (lane, index, text) =
                        (selected.lane, selected.index, selected.text.clone());
                    if let Some(draft) =
                        self.queue_selection
                            .refresh_at(&view.queued, lane, index, &text)
                    {
                        if view.editor.get_text() == text {
                            view.editor.set_text(&draft);
                        }
                    }
                }
                self.sync_queue_selection(view);
            }
            TurnUpdate::StatusUpdate => {}
        }
        self.dirty = true;
    }

    /// The agent run ended: the busy state clears and the held bash cards stream into the
    /// transcript. A pending retry countdown is not run state — the daemon holds the
    /// failed attempt's `agent_end` until after `auto_retry_start`, so it survives here
    /// and the retry loop's own frames close it.
    fn end_run(&mut self, view: &mut AgentView) {
        self.apply_run_event(RunEvent::Ended, view);
        // A run that ends without its `turn_end` (a pre-run abort, a detach) still
        // leaves no live streaming slot behind.
        self.streaming_index = None;
        Self::flush_pending_bash(view);
        // A detached run's `turn_end` never arrives: its open cards settle here.
        crate::snapshot::settle_pending_tool_cards(
            view,
            &mut self.pending_tools,
            &mut self.aborted_tools,
            "the turn ended before this call returned",
        );
    }

    /// The abort ladder shared by the Ctrl+C and Escape interrupts: a compacting session aborts the
    /// compaction run, a streaming turn aborts through `abort_and_send_queued`, an idle session
    /// stops a parked backgrounded cell through the scoped abort, and a running user bash aborts
    /// alongside. The side-question abort stays at the call sites.
    pub(super) fn interrupt_running_work(&mut self, view: &mut AgentView) {
        // Abort the trace upload sweep first.
        if let Some(run) = &self.trace_upload {
            run.cancel.cancel();
        }
        if view.compaction.is_some() {
            // The interrupt cancels the compaction run only — the agent is not
            // streaming, so no turn abort goes out.
            self.abort_compaction(view.compaction_generation);
        } else if self.run_busy() {
            // No transient abort hint: the aborted turn's own assistant row carries
            // the interrupt, so nothing is noted here.
            self.abort_turn();
            self.apply_run_event(RunEvent::Interrupted, view);
        } else if self
            .client
            .supports_session_server_capability("background_cell_abort")
        {
            // The scoped abort touches nothing but a parked backgrounded
            // cell, so every idle press may send it; a peer without the
            // capability keeps the old no-op behavior.
            self.abort_background_cell();
        }
        // A running user-bash command aborts the same way; the settled run
        // reports cancelled through its bash_end.
        if self.user_bash_running {
            self.abort_user_bash();
        }
    }

    /// The idle scoped abort (`abort` with scope `background_cell`): stop
    /// only the session's parked backgrounded cell, never the queues, and
    /// note when one was stopped (an idle press with no such cell stays
    /// silent).
    fn abort_background_cell(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let notes = self.notes.clone();
        tokio::spawn(async move {
            let command = DaemonCommand::Abort {
                id: None,
                active_session_id,
                scope: Some("background_cell".to_string()),
                rest: Map::default(),
            };
            match client.request(command).await {
                Ok(response) if response.success => {
                    let stopped = response
                        .data
                        .as_ref()
                        .and_then(|data| data.get("stoppedBackgroundCell"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if stopped {
                        let _ = notes.send("the backgrounded cell was stopped".to_string());
                    }
                }
                Ok(response) => {
                    let _ = notes.send(format!(
                        "the background-cell cancel failed: {}",
                        response
                            .error
                            .unwrap_or_else(|| "unknown error".to_string())
                    ));
                }
                Err(error) => {
                    let _ = notes.send(format!("the background-cell cancel failed: {error:#}"));
                }
            }
        });
    }

    /// Apply an assistant message frame: an open streaming message is updated in place; otherwise
    /// the message expands into a chat component plus a card per tool call.
    fn apply_assistant_message(
        &mut self,
        message: &Value,
        streaming: bool,
        stream_event: Option<&Value>,
        view: &mut AgentView,
    ) {
        if let Some(event) = stream_event {
            Self::track_stream_activity(event, view);
        }
        let (blocks, tool_calls) = assistant_message_parts(message);
        // A message_start always opens a new streaming message; later frames
        // update it in place.
        let starts_message = stream_event
            .and_then(|event| event.get("type"))
            .and_then(Value::as_str)
            == Some("start");
        let usage_output = message
            .get("usage")
            .and_then(|usage| usage.get("output"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if streaming {
            if starts_message {
                self.working_tokens.start_message();
            }
            let content_chars: u64 = blocks
                .iter()
                .map(|block| match block {
                    MessageBlock::Text(text) | MessageBlock::Thinking(text) => {
                        text.chars().count() as u64
                    }
                })
                .sum();
            let current = self
                .working_tokens
                .apply_streaming(usage_output, content_chars);
            if let Some(working) = &mut view.working {
                working.tokens = working.tokens.max(current);
            }
        } else {
            self.working_tokens.settle(usage_output);
            self.record_speed_sample(message, view);
        }
        if let Some(text) = blocks.iter().rev().find_map(|block| match block {
            MessageBlock::Text(text) => Some(text.clone()),
            MessageBlock::Thinking(_) => None,
        }) {
            self.last_assistant_text = Some(text);
        }
        let has_tool_calls = !tool_calls.is_empty();
        if starts_message {
            self.streaming_index = None;
        }
        let (timestamp_ms, context_tokens, model) = if streaming {
            (None, None, None)
        } else {
            (
                crate::snapshot::message_timestamp_ms(message).map(|ms| ms as i64),
                crate::snapshot::message_total_tokens(message),
                crate::snapshot::message_model_label(
                    message,
                    view.chrome.thinking_suffix.as_deref(),
                ),
            )
        };
        match self.streaming_index {
            Some(index) => {
                view.prepare_entry_mutation(index);
                if let Some(ChatEntry::Assistant(open)) = view.chat.get_mut(index) {
                    open.blocks = blocks;
                    open.has_tool_calls = has_tool_calls;
                    open.streaming = streaming;
                    if !streaming {
                        open.timestamp_ms = timestamp_ms;
                        open.context_tokens = context_tokens;
                        open.model = model;
                    }
                }
                view.mark_entry_stale(index);
            }
            None => {
                if !blocks.is_empty() {
                    view.push_entry(ChatEntry::Assistant(Box::new(
                        crate::chat::AssistantMessage {
                            blocks,
                            has_tool_calls,
                            streaming,
                            error: None,
                            aborted: false,
                            timestamp_ms,
                            context_tokens,
                            model,
                        },
                    )));
                    self.streaming_index = Some(view.chat.len() - 1);
                }
            }
        }
        for (id, name, args) in &tool_calls {
            // A streamed tool call first appears queued; the execution start flips it to running,
            // later frames refresh its name and args. The failed run's late frames touch no card.
            if !self.aborted_tools.contains(id) {
                crate::snapshot::apply_streamed_tool_card(view, id, name, args);
            }
            if starts_message {
                // A new assistant message re-arms a reused id; a late `message_update` from a
                // failed run must not. The re-armed invocation's next frame pushes its own fresh
                // card.
                self.aborted_tools.remove(id);
            }
            // `message_update` registers every streamed call in the pending map
            // (`message_start` and the final frame never do).
            if streaming && !starts_message && !self.aborted_tools.contains(id) {
                self.pending_tools.insert(id.clone());
            }
        }
        if !streaming {
            let open = self.streaming_index.take();
            self.finalize_assistant_error(message, &tool_calls, open, view);
        }
        self.update_live_context_usage(message, view);
    }

    /// Update the tray context gauge immediately from real provider-reported
    /// usage on streaming (`message_update`) and settled (`message_end`)
    /// assistant messages rather than waiting until `agent_end`.
    fn update_live_context_usage(&mut self, message: &Value, view: &mut AgentView) {
        let Some(tokens) = crate::chrome::ContextUsage::tokens_from_assistant_message(message)
        else {
            return;
        };
        let Some(context_window) = self
            .context_window
            .or_else(|| {
                self.current_model_entry(view)
                    .map(|model| model.context_window)
            })
            .filter(|&window| window > 0)
        else {
            return;
        };
        self.context_window = Some(context_window);
        let next = Some(crate::chrome::ContextUsage {
            tokens,
            context_window,
        });
        // Live real usage supersedes a pending post-compaction stats refresh
        // (which would still report `tokens: null` and hide this gauge).
        self.compaction_settled = false;
        if self.context != next {
            self.context = next;
            view.chrome.context = next;
            self.dirty = true;
        }
    }

    /// The final frame of a failed assistant message renders its error row: `aborted` always shows,
    /// `error` only when the message carries no tool calls. A content-less provider failure stacks
    /// its own error row per failed attempt instead of decorating the previous reply.
    fn finalize_assistant_error(
        &mut self,
        message: &Value,
        tool_calls: &[(String, String, Value)],
        open: Option<usize>,
        view: &mut AgentView,
    ) {
        // An aborted run's row text is the client's own — the retry count and the working-elapsed
        // suffix never ride the wire — and every pending tool card settles with the failure text.
        let stop_reason = message.get("stopReason").and_then(Value::as_str);
        let abort_text = if stop_reason == Some("aborted") {
            Some(crate::chat::live_abort_text(
                view.retry.as_ref().map_or(0, |retry| retry.attempt),
                view.working_since.map(|since| since.elapsed().as_secs()),
            ))
        } else {
            None
        };
        if abort_text.is_some() || stop_reason == Some("error") {
            // Lifecycle failures can emit agent_end before any turn_end:
            // the terminal message itself decides the run's outcome.
            self.run_outcome = if abort_text.is_some() {
                crate::program_status::Status::Idle
            } else {
                crate::program_status::Status::Error
            };
            let settle_text = abort_text.clone().unwrap_or_else(|| {
                message
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("Error")
                    .to_string()
            });
            crate::snapshot::settle_pending_tool_cards(
                view,
                &mut self.pending_tools,
                &mut self.aborted_tools,
                &settle_text,
            );
        }
        let Some(error) = crate::snapshot::assistant_error_row(message, tool_calls) else {
            return;
        };
        let error = match abort_text {
            Some(text) => crate::snapshot::AssistantErrorRow {
                text,
                aborted: true,
            },
            None => error,
        };
        self.turn_error_shown = true;
        if let Some(index) = open {
            view.prepare_entry_mutation(index);
            if let Some(ChatEntry::Assistant(entry)) = view.chat.get_mut(index) {
                entry.error = Some(error.text);
                entry.aborted = error.aborted;
                view.mark_entry_stale(index);
                return;
            }
        }
        view.push_entry(ChatEntry::Assistant(Box::new(
            crate::chat::AssistantMessage {
                blocks: Vec::new(),
                has_tool_calls: false,
                streaming: false,
                error: Some(error.text),
                aborted: error.aborted,
                ..Default::default()
            },
        )));
    }

    /// Attach a (partial or final) tool result to the matching card. Returns whether the result
    /// landed (a card exists and is not aborted): the caller's loader work rides the same gate.
    fn apply_tool_result(
        &mut self,
        tool_call_id: &str,
        result: &Value,
        is_error: bool,
        partial: bool,
        view: &mut AgentView,
    ) -> bool {
        let result = ToolResultView {
            content: result
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            details: result.get("details").cloned().unwrap_or(Value::Null),
            is_error,
        };
        // The result lands on the newest card carrying the id; the older settled
        // card keeps its sweep-written result.
        let card_index = view
            .chat
            .iter()
            .rposition(|entry| matches!(entry, ChatEntry::Tool(card) if card.id == tool_call_id));
        if let Some(index) = card_index {
            view.prepare_entry_mutation(index);
            if let Some(ChatEntry::Tool(card)) = view.chat.get_mut(index) {
                // The failed frame's sweep owns the call: late result frames land on nothing.
                if self.aborted_tools.contains(tool_call_id) || card.aborted {
                    return false;
                }
                card.result = Some(result);
                card.result_partial = partial;
                if !partial {
                    card.ended_at = Some(std::time::Instant::now());
                    self.pending_tools.remove(tool_call_id);
                    self.track_ipython_bash_rendered(card);
                }
                view.mark_entry_stale(index);
                return true;
            }
        }
        false
    }

    /// Count live timer starts with the session's other interaction counters.
    fn track_live_tool_timer(&self) {
        let Some(telemetry) = self.telemetry.clone() else {
            return;
        };
        tokio::spawn(async move {
            telemetry.live_tool_timer_started().await;
        });
    }

    /// `tui ipython bash rendered`: the settled ipython card that renders
    /// as bash reports its bash share, primitives only.
    fn track_ipython_bash_rendered(&self, card: &crate::tool_card::ToolCallCard) {
        if !pa_types::ai::is_python_tool_name(&card.name) {
            return;
        }
        let Some(stats) = crate::tool_card::ipython::bash_dominated_stats(card) else {
            return;
        };
        let Some(telemetry) = self.telemetry.clone() else {
            return;
        };
        tokio::spawn(async move {
            telemetry
                .ipython_bash_rendered(stats.bash_lines, stats.cell_lines, stats.count)
                .await;
        });
    }

    /// Update the loader activity label (agent-activity tracker subset).
    fn set_working_activity(activity: &'static str, download: bool, view: &mut AgentView) {
        if let Some(working) = &mut view.working {
            working.activity = activity;
            working.download = download;
        }
    }
}
