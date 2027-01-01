//! The open/attach/reattach pipeline (the session selection's open, the
//! §10 reattach, the attach fold, and the transcript rebuild it feeds),
//! the stats refresh, and the detach/exit request helpers.
use super::{
    attach_capabilities, attach_data_from_response, create_session, last_assistant_text_of, mpsc,
    reconstruct, resume_hint_from_stats, ActivityUpdates, AgentView, BTreeMap, ChatEntry,
    CompactionAbortNote, CompactionReason, CompactionState, Context, DaemonClient, DaemonCommand,
    DockFold, Duration, GoalView, HashSet, InteractiveOptions, LoaderTokenTracker, Map,
    ModelCatalogUpdate, Overlay, PromptOrder, PromptSubmitNote, ReattachOutcome, RebuildKind,
    RecoveryKind, ReloadNote, Result, ResyncBash, RunEvent, RunState, SessionNameNote,
    SessionSelection, SessionUi, ShareNote, TranscriptPageNote, UpdateNote, Value,
    EXIT_DETACH_TIMEOUT_MS, EXIT_STATS_TIMEOUT_MS, UI_REQUEST_TIMEOUT_MS,
};

/// An attach's daemon replies, fetched before the session folds any of them.
pub(super) struct AttachFetch {
    attach: crate::snapshot::AttachData,
    /// The live roster snapshot (empty when the subscription failed).
    roster: Vec<Value>,
    /// A first-content-frame attach's `heartbeats_list` reply.
    heartbeats: Option<Value>,
    /// A first-content-frame attach's `list_kernel_bash` reply.
    bash: Option<Value>,
}

/// The daemon half of an attach (see [`SessionUi::attach_request`]).
pub(super) struct AttachRequest {
    client: DaemonClient,
    /// The id the view is bound to now, detached once the new attach lands.
    previous: String,
    telemetry_disabled: Option<bool>,
    kernel_bash: bool,
    dock_fold: DockFold,
}

impl AttachRequest {
    pub(super) async fn fetch(self, active_session_id: &str) -> Result<AttachFetch> {
        let Self {
            client,
            previous,
            telemetry_disabled,
            kernel_bash,
            dock_fold,
        } = self;
        // A direct link is bound to one session: drop it when switching.
        if client
            .direct_session_id()
            .is_some_and(|direct| direct != active_session_id)
        {
            client.drop_direct();
        }
        // The primary interactive connection sends its Herdr pane identity
        // with attach so an env-less session (e.g. cron-created) can adopt
        // it (adopt-if-absent, never rebind — the daemon owns that rule);
        // a client outside a Herdr pane sends nothing (the wire keeps its
        // tip shape).
        let client_env = {
            let env =
                pa_types::daemon::herdr_env::collect_client_env(|key| std::env::var(key).ok());
            (!env.is_empty()).then_some(env)
        };
        let attach_command = || DaemonCommand::Attach {
            id: None,
            active_session_id: active_session_id.to_string(),
            client_id: None,
            // `elide_snapshot_images`: the transcript arrives without the base64 image
            // payloads, so an image-heavy session's attach stops transferring megabytes.
            capabilities: Some(attach_capabilities()),
            resume_cursor: None,
            telemetry_disabled,
            recovery_config: None,
            env: client_env.clone(),
            launch_env: None,
            rest: Map::default(),
        };
        let direct_attached = client
            .upgrade_direct(active_session_id)
            .await
            .unwrap_or(false);
        let data = match client.request_ok(attach_command()).await {
            Ok(data) => data,
            Err(error) => {
                if !direct_attached {
                    return Err(error);
                }
                client.drop_direct();
                client.request_ok(attach_command()).await?
            }
        };
        let attach = attach_data_from_response(data)?;
        // Retire the superseded id's subscription, addressed by the previous id (the detach
        // must target the OLD address, not the newly adopted one).
        if !previous.is_empty() && previous != attach.active_session_id {
            let _ = super::ui_request(
                &client,
                DaemonCommand::Detach {
                    id: None,
                    active_session_id: Some(previous),
                    rest: Map::default(),
                },
            )
            .await;
        }
        // A first-content-frame attach fetches the dock's heartbeat and kernel-bash rows
        // BEFORE it folds (the operator's 2026-09-26 zero-shift ruling); a failed fetch
        // leaves the cleared registry.
        let (heartbeats, bash) = if dock_fold == DockFold::FirstFrame {
            let heartbeats = super::ui_request(
                &client,
                DaemonCommand::HeartbeatsList {
                    id: None,
                    active_session_id: None,
                    rest: Map::default(),
                },
            );
            let bash = async {
                if !kernel_bash {
                    return None;
                }
                super::ui_request(
                    &client,
                    DaemonCommand::ListKernelBash {
                        id: None,
                        active_session_id: attach.active_session_id.clone(),
                        rest: Map::default(),
                    },
                )
                .await
                .ok()
            };
            let (heartbeats, bash) = tokio::join!(heartbeats, bash);
            (heartbeats.ok(), bash)
        } else {
            (None, None)
        };
        // The subagent summary follows the fresh session's family; a failed subscription
        // degrades to no counts. The snapshot is the last request: it folds right behind its
        // reply, so roster pushes cannot pile up between the snapshot and the fold while the
        // dock fetches run.
        let roster = client
            .request(DaemonCommand::RosterSubscribe {
                id: None,
                rest: Map::default(),
            })
            .await
            .ok()
            .filter(|response| response.success)
            .and_then(|response| {
                response
                    .data
                    .as_ref()
                    .and_then(|data| data.get("roster"))
                    .and_then(Value::as_array)
                    .cloned()
            })
            .unwrap_or_default();
        Ok(AttachFetch {
            attach,
            roster,
            heartbeats,
            bash,
        })
    }
}

impl SessionUi {
    /// Create/attach per the session selection and return the live state.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        client: DaemonClient,
        options: &InteractiveOptions,
        notes: mpsc::UnboundedSender<String>,
        compaction_abort_notes: mpsc::UnboundedSender<CompactionAbortNote>,
        session_name_notes: mpsc::UnboundedSender<SessionNameNote>,
        prompt_notes: mpsc::UnboundedSender<PromptSubmitNote>,
        share_notes: mpsc::UnboundedSender<ShareNote>,
        reload_notes: mpsc::UnboundedSender<ReloadNote>,
        update_notes: mpsc::UnboundedSender<UpdateNote>,
        traces_upload_notes: mpsc::UnboundedSender<crate::traces::TraceUploadAllNote>,
        catalog_updates: mpsc::UnboundedSender<ModelCatalogUpdate>,
        auth_panel_notes: mpsc::UnboundedSender<crate::auth_panel::AuthPanelRequest>,
        activity_updates: ActivityUpdates,
        page_notes: mpsc::UnboundedSender<TranscriptPageNote>,
    ) -> Result<SessionUi> {
        let active_session_id = match &options.session {
            SessionSelection::New => create_session(&client, options, None).await?,
            SessionSelection::NewChild { rlm_depth, .. } => {
                let id = create_session(&client, options, None).await?;
                // `tui agents new scoped`, fire-and-forget (the
                // `subagents_view_opened` pattern): the open never waits on
                // the telemetry flush.
                if let Some(telemetry) = options.telemetry.clone() {
                    let depth = *rlm_depth;
                    tokio::spawn(async move {
                        telemetry.scoped_agent_created(depth).await;
                    });
                }
                id
            }
            SessionSelection::Attach(id) => id.clone(),
            SessionSelection::Resume(_) => {
                create_session(&client, options, Some(&options.session)).await?
            }
        };
        // The single prompt-submit worker (see [`PromptOrder`]) lives with the orders channel: the
        // session drops its sender, so the task never outlives the run.
        let (orders_tx, orders_rx) = mpsc::unbounded_channel::<PromptOrder>();
        tokio::spawn(Self::prompt_submit_worker(orders_rx, prompt_notes.clone()));
        let mut session = SessionUi {
            client,
            active_session_id: String::new(),
            session_id: String::new(),
            attach_event_generation: String::new(),
            attach_event_sequence: 0,
            last_event_sequence: 0,
            attach_cursor_present: false,
            session_name: None,
            cwd: options.cwd.clone(),
            session_cwd: options.cwd.clone(),
            resume_changed: false,
            session_dir: options.session_dir.clone(),
            script_path: options.script_path.clone(),
            model_selection: options.model_selection.clone(),
            model_catalog: options.model_catalog.clone(),
            model_configured_providers: options.model_configured_providers.clone(),
            model_recent_models: options.model_recent_models.clone(),
            default_thinking_level: options.default_thinking_level.clone(),
            models_fetched_at: None,
            catalog_updates,
            heartbeat_updates: activity_updates.heartbeats,
            telemetry_disabled: options.telemetry_disabled,
            code_block_indent: options.code_block_indent.clone(),
            mermaid_mode: options.mermaid_mode,
            tree_filter_mode: crate::tree_list::filter_mode_from_str(&options.tree_filter_mode),
            branch_summary_skip_prompt: options.branch_summary_skip_prompt,
            last_status_index: None,
            theme_override_applied: false,
            theme_preview_active: false,
            pending_startup_theme: None,
            show_images: options.show_images,
            fullscreen_mouse: options.fullscreen_mouse,
            service_tier: None,
            pending_model_fallback_message: None,
            speed_display_enabled: false,
            speed_stats: None,
            client_settings: options.client_settings.clone(),
            anthropic_subscription_warning_shown: false,
            anthropic_warning_mark_pending: std::sync::Arc::default(),
            active_side_question_id: None,
            side_question_counter: 0,
            share: None,
            reload: None,
            reload_notes,
            share_notes,
            trace_upload: None,
            traces_upload_notes,
            pending_traces_login: None,
            traces_login_run: None,
            traces_login_gen: 0,
            pasted_images: BTreeMap::default(),
            next_image_marker_id: 1,
            pending_snapshot: None,
            trim_after_frame: false,
            pending_model: None,
            pending_model_provider: None,
            pending_thinking_suffix: None,
            pending_queue: None,
            queue_selection: crate::queued::QueueSelection::default(),
            context: None,
            context_window: None,
            list_rows: Vec::new(),
            run_state: RunState::Idle,
            pending_run_streaming: None,
            run_outcome: crate::program_status::Status::Done,
            outcome_after_compaction: None,
            settled: None,
            steering_mode: "all".to_string(),
            streaming_index: None,
            working_tokens: LoaderTokenTracker::default(),
            turn_error_shown: false,
            pending_tools: HashSet::default(),
            aborted_tools: HashSet::default(),
            last_assistant_text: None,
            osc_sink: crate::clipboard::OscSink::Stdout,
            traces: options.traces.clone(),
            provider_auth: options.provider_auth.clone(),
            pending_model_sign_in: None,
            auth_panel_notes,
            auth_panel_cancel: None,
            update_commands: options.update_commands.clone(),
            update_notes,
            exit_requested: false,
            open_agents_view: false,
            scoped_agents_view: None,
            roster: Vec::new(),
            heartbeat_catalog: Vec::new(),
            heartbeat_refresh_in_flight: false,
            heartbeat_refresh_queued: false,
            heartbeat_refresh_epoch: 0,
            command_updates: activity_updates.commands,
            command_run: None,
            command_outcomes: activity_updates.command_outcomes,
            command_refresh_epoch: 0,
            skill_commands_cache: Vec::new(),
            bash_activities: serde_json::json!({"activities": []}),
            bash_list_epoch: 0,
            session_closed: false,
            bash_updates: activity_updates.bash,
            factory_graph: serde_json::json!({"runs": []}),
            factory_overview: serde_json::json!({"runs": []}),
            factory_view_session: None,
            factory_refresh_in_flight: false,
            factory_refresh_queued: false,
            factory_list_epoch: 0,
            factory_node_epoch: 0,
            factory_updates: activity_updates.factory,
            library_updates: activity_updates.library,
            library_list_epoch: 0,
            library_detail_epoch: 0,
            library_overview_in_flight: false,
            library_overview_epoch: 0,
            factory_selected_run: None,
            subagents_focused: false,
            activity_group: crate::chrome::ActivityGroup::Subagents,
            subagent_counts: crate::subagents::SubagentCounts::default(),
            session_file: None,
            pending_selection: None,
            pending_selection_rlm_depth: None,
            pending_selection_origin: None,
            return_to_agents_view: !options.no_session,
            panel_returns_to_agents_view: false,
            client_auth: options.client_auth.clone(),
            keybindings: options.keybindings.clone(),
            prompt_stash: options.prompt_stash.clone(),
            stash_session_id: String::new(),
            dirty: true,
            ctrl_c_hint_until: None,
            goal_view: GoalView::new(),
            notes,
            compaction_abort_notes,
            session_name_notes,
            session_name_epoch: 0,
            prompt_orders: orders_tx,
            input_submission_generation: 0,
            prompt_in_flight: 0,
            compaction_settled: false,
            window: super::window::TranscriptWindow::default(),
            page_notes,
            telemetry: options.telemetry.clone(),
            scroll_adoption_emitted: false,
            exit_reason: "daemon_closed",
            connection: crate::interactive::reconnect::Connection::Connected,
            pending_rebind: None,
            exit_guard: crate::exit_guard::ExitGuard::new(),
            escape_repeat_action: None,
            escape_repeat_until: None,
            escape_tree_shortcut_spent: false,
            user_bash_running: false,
            user_bash_card: None,
            user_bash_started_at: None,
            user_bash_counter: 0,
            resync_bash: None,
            attach_compacting: None,
            loader_anchor_ms: None,
            side_bash: None,
            side_bash_discarded: None,
            side_bash_counter: 0,
            suspend_requested: false,
            external_editor_request: None,
            pending_mcp_auth: None,
            picker_restored_draft: false,
            suspend_adoption_emitted: false,
            selection_auto_scroll: None,
            selection_adoption_emitted: false,
            copies: Vec::new(),
            pressed_hyperlink: None,
            left_mouse_dragged: false,
            dismissed_selection_on_press: false,
            opened_urls: Vec::new(),
            pressed_click: None,
            click_adoption_emitted: false,
        };
        session
            .attach_session(&active_session_id, DockFold::FirstFrame)
            .await
            .with_context(|| format!("attaching session {active_session_id}"))?;
        // The scope-back reopen's restore lands AFTER the attach: the attach's rebind reset clears
        // the focus, so the reopen's own restore must survive it.
        session.subagents_focused = options.restore_dock_focus;
        Ok(session)
    }

    /// Spec §10.2-§10.5: reattach after a restart — the fresh client replaces the dead one, the
    /// attach goes by DURABLE session id. An update reattach clears update progress, while a lost
    /// or announced-shutdown window reports the restart version-honestly.
    pub(crate) async fn reattach_after_recovery(
        &mut self,
        client: DaemonClient,
        view: &mut AgentView,
        kind: RecoveryKind,
    ) -> Result<ReattachOutcome> {
        // One reattach attempt's budget (§10.4: expiry is a RETRY outcome, never fatal). The bound
        // lives INSIDE this function — a caller-side timeout would cancel this future mid-attach
        // and skip the failure-path `close()`, leaking the half-installed client's connection.
        const REATTACH_BUDGET: Duration = Duration::from_secs(30);
        self.client = client;
        let durable = self.session_id.clone();
        if durable.is_empty() {
            // A failed reattach must not leave the half-installed client running:
            // close it; the reconnect driver installs a fresh one on its next attempt.
            self.client.hard_close();
            anyhow::bail!("the session's durable id is unknown; cannot reattach");
        }
        let anchor = self.reader_anchor(view);
        let attach = tokio::time::timeout(
            REATTACH_BUDGET,
            self.attach_session(&durable, DockFold::Held),
        )
        .await;
        match attach {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                // Same disposal: the reconnect driver installs a fresh one next attempt.
                self.client.hard_close();
                let what = match kind {
                    RecoveryKind::Update => "after the update",
                    RecoveryKind::Lost | RecoveryKind::Shutdown => "after the restart",
                };
                return Err(error.context(format!("reattaching session {durable} {what}")));
            }
            Err(_) => {
                // A wedged attach outlived the budget (§10.4): the expiry is a RETRY
                // outcome — the driver's next attempt owns the recovery.
                self.client.hard_close();
                return Ok(ReattachOutcome::AttachBudgetExceeded);
            }
        }
        self.resync_view(anchor, view).await;
        if matches!(kind, RecoveryKind::Update) {
            let transition = view.transition_update_progress(
                crate::update_progress::UpdateProgressEvent::Reattached,
            )?;
            self.dirty |= transition.changed;
            if let Some(outcome) = transition.settled {
                self.emit_update_note(outcome, view);
            }
        }
        match kind {
            RecoveryKind::Update => {}
            RecoveryKind::Lost | RecoveryKind::Shutdown => {
                // TS `formatDaemonReconnectBanner`: the recovered window reports the restart
                // version-honestly.
                let daemon_version = self
                    .client
                    .hello()
                    .get("appVersion")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let (text, status_kind) = crate::daemon_reconnect::reconnect_banner(
                    daemon_version.as_deref(),
                    env!("CARGO_PKG_VERSION"),
                );
                view.push_entry(crate::chat::ChatEntry::Status {
                    text,
                    kind: status_kind,
                });
            }
        }
        self.dirty = true;
        Ok(ReattachOutcome::Attached)
    }

    /// Detach the current session and attach `id`, rebuilding the transcript from the slim attach
    /// snapshot; a direct worker link serves the attach when the supervisor issues a ticket (a
    /// failed direct attach retries once over the supervisor). The NEW attach lands before the old
    /// id detaches: a failed re-attach must not strand the pane locally bound but server-detached.
    pub(crate) async fn attach_session(
        &mut self,
        active_session_id: &str,
        dock_fold: DockFold,
    ) -> Result<()> {
        let fetched = self
            .attach_request(dock_fold)
            .fetch(active_session_id)
            .await?;
        self.fold_attach(fetched, dock_fold);
        Ok(())
    }

    /// The daemon half of [`Self::attach_session`], detached from the session: an off-loop switch
    /// fetches on a task and folds the result with [`Self::fold_attach`].
    pub(super) fn attach_request(&self, dock_fold: DockFold) -> AttachRequest {
        AttachRequest {
            client: self.client.clone(),
            previous: self.active_session_id.clone(),
            telemetry_disabled: self.telemetry_disabled.filter(|disabled| *disabled),
            kernel_bash: self.kernel_bash_supported(),
            dock_fold,
        }
    }

    /// The session half of [`Self::attach_session`]: bind the fetched attach and stage its
    /// snapshot for the rebuild.
    pub(super) fn fold_attach(&mut self, fetched: AttachFetch, dock_fold: DockFold) {
        let AttachFetch {
            attach,
            roster,
            heartbeats,
            bash,
        } = fetched;
        // The bash slot follows the attached session's live state: the captured
        // state drives the next rebuild's resync edge.
        let state = attach.snapshot.get("state");
        let resync_bash = ResyncBash {
            was_running: self.user_bash_running,
            snap_running: state
                .and_then(|state| state.get("isBashRunning"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            snap_streaming: state
                .and_then(|state| state.get("isStreaming"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        self.user_bash_running = resync_bash.snap_running;
        self.resync_bash = Some(resync_bash);
        self.attach_compacting = Some(
            state
                .and_then(|state| state.get("isCompacting"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        let reconstructed = reconstruct(&attach);
        self.active_session_id = attach.active_session_id;
        self.session_id = reconstructed.session_id;
        self.attach_event_generation
            .clone_from(&reconstructed.event_generation);
        self.attach_event_sequence = reconstructed.last_event_sequence;
        // The live tracker starts at the attach's value; the cursor-presence gate
        // keeps a cursor-less attach from stashing a handoff.
        self.last_event_sequence = reconstructed.last_event_sequence;
        self.attach_cursor_present = reconstructed.cursor_present;
        self.connection
            .on(crate::interactive::reconnect::ConnectionEvent::Attached);
        self.session_name.clone_from(&reconstructed.session_name);
        self.service_tier.clone_from(&reconstructed.service_tier);
        self.pending_model_fallback_message = reconstructed.model_fallback_message;
        self.sync_resume_target(state);
        self.resume_changed = true;
        // The subagent summary follows the fresh session's family; the focus
        // returns to the editor.
        self.roster = roster;
        self.subagents_focused = false;
        // The dock's heartbeat rows follow `dock_fold`: a first-content-frame attach folds the
        // fetched catalog with the attach.
        match dock_fold {
            DockFold::FirstFrame | DockFold::Fresh => self.heartbeat_catalog.clear(),
            // The held dock keeps its data: an already-up surface's dock
            // must not flicker away while the background refresh runs.
            DockFold::Held => {}
        }
        match dock_fold {
            DockFold::FirstFrame => self.fold_heartbeat_catalog(heartbeats),
            DockFold::Fresh | DockFold::Held => self.spawn_heartbeat_refresh(),
        }
        // The slash-command catalog is session-scoped too; the skill commands
        // land in the autocomplete provider when the response arrives.
        self.spawn_command_catalog_refresh();
        // The dock's bash rows follow the same `dock_fold` contract; a failed fold
        // fetch leaves the cleared registry (the 2s poll refills). The attached
        // session is live, so its kernel-bash list flows again.
        self.session_closed = false;
        match dock_fold {
            DockFold::FirstFrame | DockFold::Fresh => {
                self.bash_activities = serde_json::json!({"activities": []});
                // The factory lane's cache dies with the previous
                // session too: the dock count and the page mount must
                // never show another session's runs (the 2s poll
                // refills; the spawn below asks for the first frame).
                self.factory_graph = serde_json::json!({"runs": []});
            }
            DockFold::Held => {}
        }
        self.activity_group = crate::chrome::ActivityGroup::Subagents;
        match dock_fold {
            DockFold::FirstFrame => self.fold_bash_activities(bash),
            DockFold::Fresh | DockFold::Held => self.spawn_bash_activity_refresh(),
        }
        // The refilled factory cache is a background refresh away on
        // every fold (the poll's serialization makes an immediate
        // request safe — the in-flight slot frees on its own cycle).
        self.spawn_factory_refresh();
        self.pending_model = reconstructed.model_id;
        self.pending_model_provider = reconstructed.model_provider;
        self.pending_thinking_suffix = reconstructed.thinking_suffix;
        // The tray's context usage follows the attach snapshot (TS
        // `createAgentConnectionState` carries `contextUsage`, and TS's
        // open path never blocks its first frame on a `getSessionStats`
        // fetch — `refreshConnectionContextUsage` runs only after a turn
        // or compaction settles): the rebuild below re-syncs it into the
        // chrome exactly like the other reconstructed session fields.
        self.context = reconstructed.context_usage;
        self.context_window = reconstructed.context_window;
        self.last_assistant_text = last_assistant_text_of(&reconstructed.chat);
        self.pending_queue = Some(reconstructed.queued);
        self.pending_snapshot = Some(reconstructed.chat);
        self.loader_anchor_ms = reconstructed.last_user_prompt_ms;
        self.goal_view.seed(reconstructed.goal.unwrap_or_default());
        self.settled = None;
        self.outcome_after_compaction = None;
        // The resynced state owns the loader: a turn still live behind the
        // re-attach keeps the spinner, one that died with the old link does
        // not. A compaction in flight seeds the compaction loader instead
        // (see `rebuild_view`): its `compaction_end` clears it.
        let streaming = attach
            .snapshot
            .get("state")
            .and_then(|state| state.get("isStreaming"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.pending_run_streaming = Some(streaming);
        self.run_outcome = crate::program_status::Status::Done;
        self.streaming_index = None;
        // The stash state follows the stable id of the session now rendered: the initial attach and
        // every in-place switch rebind through here.
        let stash_session_id = self.session_id.clone();
        self.bind_prompt_stash_session(&stash_session_id);
        // The attach fold's wire frame and decoded tree drop here: return their freed heap to the
        // OS instead of keeping the load's peak resident for the TUI's lifetime.
        pa_types::memory_release::trim_freed_heap();
        // The rebuild's first frame materializes the visible window; arm the
        // post-frame trim so its wrap/render churn returns too.
        self.trim_after_frame = true;
        self.window.reset(
            attach.snapshot["state"]["leafId"]
                .as_str()
                .map(str::to_owned),
            reconstructed.history_before_entry_id,
            reconstructed.backfill_seam,
        );
    }

    /// The instant a rebuilt loader anchors at, from the LAST HUMAN PROMPT's wall-clock time
    /// (operator's 2026-09-28 rule: the timer never resets on a view transition). Like TS
    /// `restoreTurnStartFromMessages`, no plausibility cap: only a FUTURE timestamp keeps the
    /// re-attach-instant anchor.
    pub(super) fn loader_anchor_instant(prompt_ms: u64) -> Option<std::time::Instant> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_millis() as u64)
            .unwrap_or_default();
        let age = now_ms.checked_sub(prompt_ms)?;
        std::time::Instant::now().checked_sub(std::time::Duration::from_millis(age))
    }

    /// The one transcript replacement: clear the chat, render the entries,
    /// and re-register decoded pending tool cards.
    pub(crate) fn replace_transcript(&mut self, entries: Vec<ChatEntry>, view: &mut AgentView) {
        view.clear_chat();
        self.last_status_index = None;
        self.pressed_click = None;
        self.pending_tools.clear();
        self.aborted_tools.clear();
        for entry in entries {
            view.push_entry(entry);
        }
        for entry in &view.chat {
            if let ChatEntry::Tool(card) = entry {
                if card.result.is_none() || card.result_partial {
                    self.pending_tools.insert(card.id.clone());
                }
            }
        }
    }

    /// Fold the pending snapshot into the view (fresh transcript, footer
    /// labels). Called after attach and after every session switch.
    pub(crate) fn rebuild_view(&mut self, view: &mut AgentView, kind: &RebuildKind) {
        let resync_bash = self.resync_bash.take();
        // The held cards' fate diverges by rebuild: a rebind drops them with the
        // old transcript, a resync keeps them mounted above the indicator.
        let held_bash = matches!(kind, RebuildKind::Resync)
            .then(|| std::mem::take(&mut view.pending_bash))
            .unwrap_or_default();
        // A rebind replaces the whole view: the previous session's open bash view
        // dies with its transcript, and the tok/sec stats restart per session.
        if matches!(kind, RebuildKind::Rebind) {
            view.close_overlay_if(|overlay| matches!(overlay, Overlay::Bash(_)));
            // The factory view dies the same death — it snapshots the
            // previous session's kernel runs, and its refresh lane must
            // not keep polling the new session's kernel for a view
            // nobody mounted — but ONLY when a different session actually
            // took the view's place. A same-session rebind (the `Unknown
            // active session` reattach in `prompt.rs` replays over the
            // same durable session) keeps the view mounted: the user
            // neither switched sessions nor closed the view, and its
            // refresh lane re-targets the reattached session's kernel on
            // the next tick.
            // The page dies only when it was mounted under a DIFFERENT
            // session: a same-session rebind (the `Unknown active session`
            // reattach) keeps the page and its count — the kernel and its
            // runs did not change. A page that was never mounted owns no
            // state here; the attach fold owns the cache's cross-session
            // reset (every rebind path attaches first, so a switch's
            // stale cache is cleared before the rebuild lands).
            if self
                .factory_view_session
                .as_deref()
                .is_some_and(|session| session != self.session_id)
            {
                view.close_overlay_if(|overlay| matches!(overlay, Overlay::Factory { .. }));
                self.factory_selected_run = None;
                self.factory_view_session = None;
                self.factory_graph = serde_json::json!({"runs": []});
            }
            // A same-session reattach replaces the worker but keeps this
            // mounted page, so retarget its outstanding node request to the
            // new active-session id. The epoch drops any reply from before
            // the reattach instead of leaving the page blank.
            let reattached_node = self
                .factory_view_session
                .as_deref()
                .filter(|session| *session == self.session_id.as_str())
                .and(view.run_page())
                .and_then(|factory_view| factory_view.node.as_ref())
                .map(|node| {
                    (
                        node.run_id.clone(),
                        node.state_id.clone(),
                        // The instance the user asked for: a view still
                        // loading it (a return from a child session) has
                        // no selection yet, only the requested selector.
                        node.target().instance,
                    )
                });
            if let Some((run_id, state_id, selector)) = reattached_node {
                self.open_factory_node(view, &run_id, &state_id, selector);
            }
            // The goal panel dies with the old session too: it is a
            // snapshot of the previous session's goal state, and until
            // the new session's own `goal_update` lands it would keep
            // owning the frame over the rebind with stale content.
            // The machines page dies only when another session took its
            // place (it tells its own rows from other sessions' by the
            // session that opened it); a same-session reattach keeps it,
            // like the run page.
            let foreign_page =
                |page: &crate::factory_view::LibraryView| !page.opened_by(&self.session_id);
            view.close_overlay_if(|overlay| match overlay {
                Overlay::Goal(_) | Overlay::Info(_) => true,
                Overlay::Library(page) => foreign_page(page),
                _ => false,
            });
            if let Some(Overlay::Factory { page, .. }) = view.overlay.as_mut() {
                if page.as_deref().is_some_and(foreign_page) {
                    *page = None;
                }
            }
            // An agents-view panel the rebind tore down takes its return-to-agents-view flag
            // with it; a kept machines or run page keeps it.
            self.panel_returns_to_agents_view &= matches!(
                view.overlay,
                Some(Overlay::Factory { .. } | Overlay::Library(_))
            );
            self.speed_stats = None;
            view.chrome.speed_text = None;
        }
        // Retry countdowns belong to the previous event stream. The fresh
        // snapshot's activity flags own this attachment; only a new retry
        // event can establish a countdown for it.
        view.retry = None;
        // A compaction in flight behind the attach keeps its loader until its
        // `compaction_end`; the snapshot names no reason, so the wire's
        // fallback (`manual`) labels it.
        if let Some(compacting) = self.attach_compacting.take() {
            view.compaction = None;
            if compacting {
                view.compaction_generation += 1;
                view.compaction = Some(CompactionState {
                    reason: CompactionReason::Manual,
                    custom_instructions: None,
                    summary: String::new(),
                });
            }
        }
        let snapshot = self.pending_snapshot.take().unwrap_or_default();
        self.replace_transcript(snapshot, view);
        if let Some(message) = self.pending_model_fallback_message.take() {
            view.push_entry(ChatEntry::Status {
                text: format!("\u{26a0} {message}"),
                kind: crate::chat::StatusKind::Warning,
            });
            self.last_status_index = None;
        }
        if let Some(model) = self.pending_model.take() {
            view.chrome.model_id = Some(model);
            view.chrome.model_provider = self.pending_model_provider.take();
        }
        // The tray badge mirrors the session-scoped tier on every rebuild: an
        // attach that reports no tier clears the previous session's badge.
        view.chrome.service_tier.clone_from(&self.service_tier);
        // The tray's effort suffix moves with the same snapshot; the bare name
        // wins when the state reports neither.
        view.chrome.thinking_suffix = self.pending_thinking_suffix.take();
        view.queued = self.pending_queue.take().unwrap_or_default();
        // Any browse selection belonged to the previous queue and drops.
        let _ = self.queue_selection.reset();
        view.queue_selected = None;
        view.chrome.chat_name = self.session_display();
        view.chrome.context = self.context;
        // The rebuilt transcript invalidates the announcement row tracking;
        // the goal state itself carries over (seeded at attach).
        self.goal_view.reset_row_tracking();
        self.sync_goal_tray(view);
        self.sync_activity_dock(view);
        view.pending_bash = held_bash;
        // The rebuild decides the mounted card's fate: a rebind drops it with the old transcript; a
        // resync runs the bashFinished edge — a run that ended behind the dead link settles its
        // card with an unknown exit.
        match kind {
            RebuildKind::Rebind => {
                self.user_bash_card = None;
                self.user_bash_started_at = None;
            }
            RebuildKind::Resync => {
                if let Some(resync) = resync_bash {
                    let bash_finished = resync.was_running && !resync.snap_running;
                    if bash_finished {
                        if let Some(card_id) = self.user_bash_card.take() {
                            if let Some(index) = view.chat.iter().position(|entry| {
                                matches!(entry, ChatEntry::BashExecution(card) if card.id == card_id)
                            }) {
                                if let Some(ChatEntry::BashExecution(card)) =
                                    view.chat.get_mut(index)
                                {
                                    card.set_complete(None, false, false, None);
                                }
                                view.mark_entry_stale(index);
                            } else if let Some(card) = view
                                .pending_bash
                                .iter_mut()
                                .find(|card| card.id == card_id)
                            {
                                card.set_complete(None, false, false, None);
                            }
                            self.user_bash_started_at = None;
                            // TS flushes inside the active-component branch:
                            // a side run (no mounted card) never flushes.
                            if !resync.snap_streaming {
                                Self::flush_pending_bash(view);
                            }
                        }
                        if self.side_bash.take().is_some() {
                            if let Some(pane) = view.side_pane.as_mut() {
                                if let Some(bash) = pane.bash.as_mut() {
                                    bash.running = false;
                                }
                            }
                        }
                        self.side_bash_discarded = None;
                    }
                }
            }
        }
        if let Some(streaming) = self.pending_run_streaming.take() {
            self.apply_run_event(RunEvent::Attached { streaming }, view);
        }
        view.follow();
        // An open `/heartbeats` picker follows the rebuilt session's catalog — otherwise a rebind
        // leaves it showing the previous session's rows.
        if let Some(Overlay::Heartbeats(picker)) = view.overlay.as_mut() {
            picker.apply_catalog(self.heartbeat_catalog.clone(), None);
        }
        // The brand splash is the EMPTY chat's header: a rebuild that folds a non-empty transcript
        // suppresses it, every rebuild into an empty chat keeps it.
        view.splash_suppressed = !view.chat.is_empty();
        self.dirty = true;
    }

    pub(super) fn sync_resume_target(&mut self, state: Option<&Value>) {
        let file = state
            .and_then(|s| s.get("sessionFile"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let cwd = state
            .and_then(|s| s.get("cwd"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map_or(self.cwd.as_path(), std::path::Path::new);
        if file != self.session_file.as_deref() || cwd != self.session_cwd {
            self.session_file = file.map(str::to_owned);
            self.session_cwd = cwd.to_owned();
            self.resume_changed = true;
        }
    }

    /// Refresh context usage from `get_session_stats`: tokens, context window,
    /// and percent. The title's spend comes from the roster pushes instead.
    pub(crate) async fn refresh_stats(&mut self) {
        let Ok(data) = self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                self.session_stats_command(),
            )
            .await
        else {
            return;
        };
        self.apply_session_stats(&data);
    }

    pub(super) fn session_stats_command(&self) -> DaemonCommand {
        DaemonCommand::GetSessionStats {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        }
    }

    /// Fold a `get_session_stats` reply's context usage into the tray.
    pub(super) fn apply_session_stats(&mut self, data: &Value) {
        // Unknown usage (tokens null right after a compaction, or a
        // response without the field) clears the tray display.
        let usage = data.get("contextUsage");
        let next = usage.and_then(crate::chrome::ContextUsage::from_wire);
        // Do not let an in-flight post-compaction stats reply (`tokens: null`)
        // clobber live real provider usage that already arrived mid-turn.
        if next.is_some() || !self.run_busy() {
            self.context = next;
        }
        if let Some(window) = usage.and_then(crate::chrome::ContextUsage::window_from_wire) {
            self.context_window = Some(window);
        }
        self.dirty = true;
    }

    /// Detach on the agents-view handoff without blocking it: a background task owns the connection
    /// until the daemon answers; the supervisor also detaches this client when the socket closes.
    pub(crate) fn detach_for_handoff(&self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_millis(EXIT_DETACH_TIMEOUT_MS),
                client.request_ok(DaemonCommand::Detach {
                    id: None,
                    active_session_id: Some(active_session_id),
                    rest: Map::default(),
                }),
            )
            .await;
            client.close();
        });
    }

    /// Detach during the exit path, bounded hard: a wedged worker socket can never hold the client
    /// open (the exit contract is exit-within-1s even then, so this must stay well under the
    /// bound).
    pub(crate) async fn detach_for_exit(&self) {
        let _ = tokio::time::timeout(
            Duration::from_millis(EXIT_DETACH_TIMEOUT_MS),
            self.client.request_ok(DaemonCommand::Detach {
                id: None,
                active_session_id: Some(self.active_session_id.clone()),
                rest: Map::default(),
            }),
        )
        .await;
    }

    /// Fetch the exit resume hint, bounded best-effort: a wedged worker or a
    /// dead connection yields no hint instead of holding the exit open.
    pub(crate) async fn exit_resume_hint(&self) -> Option<String> {
        let stats = tokio::time::timeout(
            Duration::from_millis(EXIT_STATS_TIMEOUT_MS),
            self.client.request_ok(DaemonCommand::GetSessionStats {
                id: None,
                active_session_id: self.active_session_id.clone(),
                rest: Map::default(),
            }),
        )
        .await;
        resume_hint_from_stats(&stats.ok()?.ok()?)
    }
}

#[cfg(all(test, unix))]
pub(super) use backfill_tests::mock_session_with_handler;

#[cfg(all(test, unix))]
mod backfill_tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// One session attached over a mock daemon that answers `attach` and `get_messages`.
    async fn mock_session(
        socket: &std::path::Path,
        backfill_tx: mpsc::UnboundedSender<TranscriptPageNote>,
    ) -> (SessionUi, tokio::task::JoinHandle<()>) {
        mock_session_with_capabilities(socket, backfill_tx, &[]).await
    }

    /// The mock session whose daemon hello advertises `capabilities`.
    async fn mock_session_with_capabilities(
        socket: &std::path::Path,
        backfill_tx: mpsc::UnboundedSender<TranscriptPageNote>,
        capabilities: &[&str],
    ) -> (SessionUi, tokio::task::JoinHandle<()>) {
        mock_session_with_handler(socket, backfill_tx, capabilities, |kind, _| {
            (kind == "get_messages").then(|| {
                json!({"messages": [{"role": "user", "content": "rebuilt transcript", "timestamp": 1}]})
            })
        })
        .await
    }

    /// Mock session whose daemon server delegates each incoming command to `handle_command`
    /// (`None` falls back to the standard `attach` snapshot or `{}`).
    pub(in crate::session_ui) async fn mock_session_with_handler<F>(
        socket: &std::path::Path,
        backfill_tx: mpsc::UnboundedSender<TranscriptPageNote>,
        capabilities: &[&str],
        mut handle_command: F,
    ) -> (SessionUi, tokio::task::JoinHandle<()>)
    where
        F: FnMut(&str, &Value) -> Option<Value> + Send + 'static,
    {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let mut hello = serde_json::to_vec(&json!({
            "type": "daemon_hello",
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "serverCapabilities": capabilities,
            "clientId": "mock",
        }))
        .unwrap();
        hello.push(b'\n');
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(&hello).await.unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let command = &request["command"];
                let kind = command["type"].as_str().unwrap();
                let data = handle_command(kind, command).unwrap_or_else(|| match kind {
                    "attach" => json!({
                        "activeSessionId": "s1", "snapshot": {
                            "activeSessionId": "s1", "summary": {"id": "s1", "cwd": "/tmp"},
                            "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": false},
                            "messages": [], "historyBefore": 1, "lastEventSequence": 0,
                        }, "replay": {"status": "complete", "toSequence": 0},
                        "lastEventSequence": 0,
                    }),
                    _ => json!({}),
                });
                let mut reply = serde_json::to_vec(&json!({
                    "type": "response", "id": request["id"], "command": kind,
                    "success": true, "data": data,
                }))
                .unwrap();
                reply.push(b'\n');
                write.write_all(&reply).await.unwrap();
            }
        });
        let mut options =
            crate::interactive::tests::options(crate::interactive::ModelSelection::default());
        options.socket_path = socket.to_path_buf();
        options.session = SessionSelection::Attach("s1".to_string());
        let (client, _events) = DaemonClient::connect(socket).await.unwrap();
        let session = SessionUi::open(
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
                command_outcomes: mpsc::unbounded_channel().0,
            },
            backfill_tx,
        )
        .await
        .unwrap();
        (session, server)
    }

    #[tokio::test]
    async fn queued_update_close_claims_recovery_before_local_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("update-order.sock");
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler_armed = armed.clone();
        let closing_sender = event_sender.clone();
        let (mut session, server) = mock_session_with_handler(
            &socket,
            mpsc::unbounded_channel().0,
            &[],
            move |kind, command| {
                if kind == "get_session_stats"
                    && handler_armed.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    closing_sender
                        .send(crate::daemon_client::DaemonClientEvent::DaemonClosing {
                            reason: "update".to_string(),
                            update: Some(crate::daemon_client::DaemonClosingUpdate {
                                update_id: "stats-window".to_string(),
                                sessions: Vec::new(),
                            }),
                        })
                        .unwrap();
                }
                match kind {
                    "attach" => {
                        let active_session_id = command["activeSessionId"].as_str().unwrap();
                        Some(json!({
                            "activeSessionId": active_session_id,
                            "snapshot": {
                                "activeSessionId": active_session_id,
                                "summary": {"id": active_session_id, "cwd": "/tmp"},
                                "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": false},
                                "messages": [], "historyBefore": 1, "lastEventSequence": 0,
                            }, "replay": {"status": "complete", "toSequence": 0},
                            "lastEventSequence": 0,
                        }))
                    }
                    "get_messages" => Some(json!({"messages": [{"role": "user", "content": "rebuilt transcript", "timestamp": 1}]})),
                    _ => None,
                }
            },
        )
        .await;
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        session.apply_client_event(
            crate::daemon_client::DaemonClientEvent::SessionEvent {
                active_session_id: "s1".to_string(),
                event: json!({"type": "agent_start"}),
                meta_sequence: 1,
            },
            &mut view,
        );
        assert!(session.run_busy());
        view.transition_update_progress(crate::update_progress::UpdateProgressEvent::Start)
            .unwrap();
        let mut events = Some(event_receiver);
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        event_sender
            .send(crate::daemon_client::DaemonClientEvent::SessionEvent {
                active_session_id: "s1".to_string(),
                event: json!({"type": "agent_end"}),
                meta_sequence: 2,
            })
            .unwrap();
        event_sender
            .send(crate::daemon_client::DaemonClientEvent::SessionBinding {
                previous_active_session_id: "s1".to_string(),
                active_session_id: "s2".to_string(),
            })
            .unwrap();

        let was_active = session.run_busy();
        session
            .apply_queued_update_outcome(
                &mut events,
                &mut view,
                was_active,
                Ok("9.9.9".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(
            view.update_progress.message(),
            Some("Updating Prime Agent — reconnecting…")
        );
        assert!(matches!(
            &view.update_progress,
            crate::update_progress::UpdateProgress::SettledBeforeReconnect(_)
        ));
        assert!(!view.chat.iter().any(|entry| matches!(
            entry,
            crate::chat::ChatEntry::Status { text, .. } if text.contains("Updated to")
        )));
        assert!(!armed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(session.active_session_id, "s2");
        assert!(session.pending_rebind.is_none());
        assert!(events.as_mut().unwrap().try_recv().is_err());

        let client = session.client.clone();
        session
            .reattach_after_recovery(client, &mut view, RecoveryKind::Update)
            .await
            .unwrap();
        assert_eq!(
            view.update_progress,
            crate::update_progress::UpdateProgress::Idle
        );
        assert_eq!(
            view.chat
                .iter()
                .filter(|entry| matches!(entry, crate::chat::ChatEntry::Status { text, .. } if text.contains("Updated to 9.9.9")))
                .count(),
            1
        );
        drop(session);
        server.abort();
    }

    /// A drill-in reply that lands after a run page opened over the machines page drops: Esc
    /// from the run page returns to the list as it was left, not to a drill-in.
    #[tokio::test]
    async fn a_drill_in_reply_behind_the_run_page_drops() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("drill.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            let page = crate::factory_view::LibraryView::new(Vec::new(), Vec::new(), 20);
            view.overlay = Some(Overlay::Factory {
                run: crate::factory_view::FactoryView::from_reply(&json!({ "runs": [] }), 12),
                page: Some(Box::new(page)),
            });
            let graph = json!({
                "runId": null, "specId": "rsi", "state": null,
                "machine": {"states": [{"id": "plan", "entry": true}], "transitions": [], "order": ["plan"]},
                "nodes": [],
            });
            session.apply_library_update(
                crate::session_ui::LibraryUpdate::Detail {
                    session: session.active_session_id.clone(),
                    epoch: session.library_detail_epoch,
                    name: "rsi".to_string(),
                    result: Ok(graph),
                },
                &mut view,
            );
            let page = view.machines_page().expect("the machines page stays under the run page");
            let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
            let text: String = page
                .render(&theme, 80, &crate::keybindings::KeybindingsManager::new())
                .iter()
                .flatten()
                .map(|span| span.content.as_str())
                .collect();
            assert!(!text.contains("machine: rsi"), "the hidden page stays on its list: {text}");
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and fold complete within ten seconds");
    }

    /// A node view remounted on a cold run cache (the run is not listed yet) keeps its template
    /// files unloaded, so a later refresh still fetches them; it never settles them as empty.
    #[tokio::test]
    async fn a_cold_cache_node_mount_keeps_its_files_fetch_pending() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("cold.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["factory_activity"],
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_agents_view_panel(
                crate::interactive::SessionPanel::FactoryRuns {
                    row: Some(crate::factory_view::FactoryRow::header("run-1")),
                    node: Some(crate::factory_view::node::NodeTarget {
                        run_id: "run-1".to_string(),
                        state_id: "worker".to_string(),
                        instance: None,
                    }),
                },
                true,
                &mut view,
            );
            let node = view
                .run_page()
                .and_then(|factory_view| factory_view.node.as_ref())
                .expect("the node view mounts");
            assert!(
                node.files.is_none(),
                "the files stay unloaded on a cold cache"
            );
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and node mount complete within ten seconds");
    }

    /// A same-session rebind re-requests the instance the node view asked for. A view that came
    /// back from a child session is still loading that instance: it has no selection yet, only
    /// the requested selector, and the rebind's new request must keep it.
    #[tokio::test]
    async fn a_same_session_rebind_keeps_the_requested_node_instance() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("node.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["factory_activity"],
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_agents_view_panel(
                crate::interactive::SessionPanel::FactoryRuns {
                    row: Some(crate::factory_view::FactoryRow::header("run-1")),
                    node: Some(crate::factory_view::node::NodeTarget {
                        run_id: "run-1".to_string(),
                        state_id: "worker".to_string(),
                        instance: Some((0, 1)),
                    }),
                },
                true,
                &mut view,
            );
            let target = |view: &AgentView| {
                view.run_page()
                    .and_then(|factory_view| factory_view.node.as_ref())
                    .map(crate::factory_view::node::NodeView::target)
                    .and_then(|target| target.instance)
            };
            assert_eq!(
                target(&view),
                Some((0, 1)),
                "the remount asks for the instance"
            );
            session.rebuild_view(&mut view, &RebuildKind::Rebind);
            assert_eq!(
                target(&view),
                Some((0, 1)),
                "the rebind's request keeps the instance the user asked for"
            );
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open, node mount and rebind complete within ten seconds");
    }

    /// A node reply addressed to the active id a reattach replaced still settles its request:
    /// the epoch alone names the request, so the run refresh keeps refetching the node.
    #[tokio::test]
    async fn a_node_reply_for_a_replaced_active_id_settles_its_request() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("reply.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["factory_activity"],
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_agents_view_panel(
                crate::interactive::SessionPanel::FactoryRuns {
                    row: Some(crate::factory_view::FactoryRow::header("run-1")),
                    node: Some(crate::factory_view::node::NodeTarget {
                        run_id: "run-1".to_string(),
                        state_id: "worker".to_string(),
                        instance: None,
                    }),
                },
                true,
                &mut view,
            );
            let in_flight = |view: &AgentView| {
                view.run_page()
                    .and_then(|factory_view| factory_view.node.as_ref())
                    .is_some_and(crate::factory_view::node::NodeView::request_in_flight)
            };
            assert!(in_flight(&view), "the mount sends the node request");
            let request_epoch = session.factory_node_epoch;
            // A same-session reattach replaces the active id while the request is out.
            session.active_session_id = "reattached-worker".to_string();
            session.apply_factory_update(
                crate::session_ui::FactoryUpdate::Node {
                    run_id: "run-1".to_string(),
                    state_id: "worker".to_string(),
                    request_epoch,
                    result: Err("worker replaced".to_string()),
                },
                &mut view,
            );
            assert!(!in_flight(&view), "the reply settles the request");
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open, node mount and reply complete within ten seconds");
    }

    /// A same-session rebind while the node's template-files fetch is out sends a new fetch on
    /// the reattached active session: the old fetch's reply names the replaced session and is
    /// dropped, so the view must not keep waiting on it.
    #[tokio::test]
    async fn a_same_session_rebind_refetches_the_node_files_in_flight() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("files.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["factory_activity"],
            )
            .await;
            let (factory_tx, mut factory_rx) = mpsc::unbounded_channel();
            session.factory_updates = factory_tx;
            session.factory_graph = json!({"runs": [
                {"runId": "run-1", "specId": "pipeline", "machine": {"states": []}},
            ]});
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_agents_view_panel(
                crate::interactive::SessionPanel::FactoryRuns {
                    row: Some(crate::factory_view::FactoryRow::header("run-1")),
                    node: Some(crate::factory_view::node::NodeTarget {
                        run_id: "run-1".to_string(),
                        state_id: "worker".to_string(),
                        instance: None,
                    }),
                },
                true,
                &mut view,
            );
            session.active_session_id = "s1-reattached".to_string();
            session.rebuild_view(&mut view, &RebuildKind::Rebind);
            loop {
                let update = factory_rx
                    .recv()
                    .await
                    .expect("the session holds the sender");
                if matches!(
                    update,
                    crate::session_ui::FactoryUpdate::NodeFiles { ref session, .. }
                        if session == "s1-reattached"
                ) {
                    break;
                }
            }
            drop(session);
            server.abort();
        })
        .await
        .expect("the rebind sends a files fetch on the reattached session within ten seconds");
    }

    /// A rebind that tears down an agents-view panel drops its return: a later dock-opened shells
    /// panel closes back to the dock, never to the agents view.
    #[tokio::test]
    async fn a_rebind_drops_the_agents_view_panel_return() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("panel.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_agents_view_panel(
                crate::interactive::SessionPanel::Shells { shell_id: None },
                true,
                &mut view,
            );
            session.rebuild_view(&mut view, &RebuildKind::Rebind);
            assert!(
                !matches!(view.overlay, Some(Overlay::Bash(_))),
                "the rebind tore the panel down"
            );
            session.open_bash_view(&mut view);
            let esc = crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            );
            session.handle_bash_view_key(esc, &mut view).unwrap();
            assert!(
                !matches!(view.overlay, Some(Overlay::Bash(_))),
                "Esc closed the dock's panel"
            );
            assert!(
                !session.open_agents_view && !session.exit_requested,
                "the dock's panel closes to the dock"
            );
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open, rebind and panel close complete within ten seconds");
    }

    /// A same-session rebind keeps the machines page; a page another session opened closes.
    #[tokio::test]
    async fn a_same_session_rebind_keeps_the_machines_page() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("machines.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            let page = |owner: &str| {
                Overlay::Library(crate::factory_view::LibraryView::new(
                    Vec::new(),
                    vec![owner.to_string()],
                    20,
                ))
            };
            view.overlay = Some(page(&session.session_id.clone()));
            session.rebuild_view(&mut view, &RebuildKind::Rebind);
            assert!(
                matches!(view.overlay, Some(Overlay::Library(_))),
                "the same session's page stays"
            );
            view.overlay = Some(page("another-session"));
            session.rebuild_view(&mut view, &RebuildKind::Rebind);
            assert!(view.overlay.is_none(), "another session's page closes");
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and rebinds complete within ten seconds");
    }

    /// An agents-view shell open selects its shell in the Bash panel, also when the shell lands in
    /// a later poll than the panel's first (empty) snapshot.
    #[tokio::test]
    async fn an_agents_view_shell_open_selects_its_shell() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("shell.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let shells = json!({"activities": [
                {"id": "a", "command": "cargo build", "status": "running"},
                {"id": "s2", "command": "sleep 600", "status": "running"},
            ]});
            for preloaded in [true, false] {
                let theme =
                    || crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
                let mut view = AgentView::new(theme());
                session.bash_activities = if preloaded {
                    shells.clone()
                } else {
                    json!({"activities": []})
                };
                session.open_agents_view_panel(
                    crate::interactive::SessionPanel::Shells {
                        shell_id: Some("s2".to_string()),
                    },
                    true,
                    &mut view,
                );
                if !preloaded {
                    session.apply_bash_activity(
                        crate::session_ui::bash::BashActivityUpdate::List {
                            session: session.active_session_id.clone(),
                            epoch: session.bash_list_epoch,
                            data: shells.clone(),
                        },
                        &mut view,
                    );
                }
                let Some(Overlay::Bash(bash_view)) = &view.overlay else {
                    panic!("the Bash panel is open");
                };
                let lines = bash_view.render(&theme(), 80, view.editor.keybindings());
                let selected = lines
                    .iter()
                    .map(|line| {
                        line.iter()
                            .map(|span| span.content.as_str())
                            .collect::<String>()
                    })
                    .find(|text| text.starts_with('\u{203a}'))
                    .expect("a selected row");
                assert!(
                    selected.contains("sleep 600"),
                    "preloaded {preloaded}: {selected}"
                );
            }
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and both panel opens complete within ten seconds");
    }

    /// A reload outcome closes only the reload box: the settings menu that started the reload stays
    /// open.
    #[tokio::test]
    async fn a_reload_outcome_leaves_the_settings_menu_open() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("reload.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_settings_menu(&mut view).await;
            session
                .apply_reload_outcome(Err("reload failed".to_string()), &mut view)
                .await;
            assert!(matches!(view.overlay, Some(Overlay::Settings(_))));
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and reload outcome complete within ten seconds");
    }

    #[tokio::test]
    async fn reload_outcome_preserves_invalid_theme_warning_after_success_note() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("reload-theme-warn.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            session.client_settings = Some(std::sync::Arc::new(
                crate::client_settings::ThemeStubSettings::new(
                    Some("missing-custom-theme"),
                    crate::theme::ThemeLoadContext::default(),
                ),
            ));
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session
                .apply_reload_outcome(
                    Ok(crate::session_ui::settings::ReloadOutcome {
                        catalog_warning: None,
                        theme_context: crate::theme::ThemeLoadContext::default(),
                    }),
                    &mut view,
                )
                .await;

            let statuses: Vec<(&str, crate::chat::StatusKind)> = view
                .chat
                .iter()
                .filter_map(|entry| match entry {
                    ChatEntry::Status { text, kind } => Some((text.as_str(), kind.clone())),
                    _ => None,
                })
                .collect();
            assert!(
                statuses.iter().any(|(text, kind)| {
                    text.contains("Reloaded keybindings, skills, prompts, themes")
                        && *kind == crate::chat::StatusKind::Info
                }),
                "reload confirmation missing: {statuses:?}"
            );
            assert!(
                statuses.iter().any(|(text, kind)| {
                    text.contains("missing-custom-theme")
                        && *kind == crate::chat::StatusKind::Warning
                }),
                "invalid theme warning was overwritten or dropped: {statuses:?}"
            );
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session reload theme warning test completes within ten seconds");
    }

    /// The open `/heartbeats` view paints its next-run column from the clock at paint time, so
    /// the 2s countdown tick repaints it.
    #[tokio::test]
    async fn the_countdown_tick_repaints_the_open_heartbeats_view() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("countdown.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.open_heartbeats_view(&mut view);
            session.dirty = false;
            session.refresh_heartbeat_countdowns(&mut view);
            assert!(session.dirty);
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open completes within ten seconds");
    }

    #[tokio::test]
    async fn resume_follows_replacements_in_the_attached_worker_only() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("resume.sock");
        let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
        assert!(session.resume_changed);
        assert!(session.session_file.is_none());
        session.resume_changed = false;
        let update = |id, file| {
            json!({"agentId":id, "summary":{
                "activeSessionId": id, "cwd": "/work", "sessionFile":file
            }})
        };
        session.apply_roster_update(vec![update("other", "/other.jsonl")], vec![], false);
        assert!(!session.resume_changed);
        let id = session.active_session_id.clone();
        for file in ["/original.jsonl", "/fork.jsonl"] {
            let row = update(&id, file);
            session.apply_roster_update(vec![row.clone()], vec![], false);
            assert!(std::mem::take(&mut session.resume_changed));
            assert_eq!(session.session_file.as_deref(), Some(file));
            assert_eq!(session.session_cwd, std::path::Path::new("/work"));
            session.apply_roster_update(vec![row], vec![], false);
            assert!(!session.resume_changed);
        }
        server.abort();
    }

    /// Every successful attach clears an expired re-attach window's failure: the flag is
    /// per-connection, so a recovered connection must not keep refusing submits.
    #[tokio::test]
    async fn an_attach_clears_the_reconnection_failure() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("reconnect.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            session.connection = crate::interactive::reconnect::Connection::SessionPlaneFailed(
                "the session worker is gone".to_string(),
            );
            session.attach_session("s1", DockFold::Held).await.unwrap();
            assert!(matches!(
                session.connection,
                crate::interactive::reconnect::Connection::Connected
            ));
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and re-attach complete within ten seconds");
    }

    /// The stopped session's shell as the daemon still lists it while its teardown runs.
    fn teardown_shell() -> Value {
        json!({"activities": [{"id": "a", "command": "sleep 600", "status": "running"}]})
    }

    fn close_active_session(session: &mut SessionUi, view: &mut AgentView) {
        session.apply_client_event(
            crate::daemon_client::DaemonClientEvent::SessionClosed {
                active_session_id: session.active_session_id.clone(),
                reason: "killed".to_string(),
            },
            view,
        );
    }

    /// A closed session has no live shells: neither a list issued before the close nor the next
    /// poll's list repopulates the dock, even while the daemon still lists the shell.
    #[tokio::test]
    async fn a_closed_session_renders_zero_shells() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("closed.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["kernel_bash_activity"],
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            session.bash_activities = teardown_shell();
            session.spawn_bash_activity_refresh();
            let in_flight = session.bash_list_epoch;
            close_active_session(&mut session, &mut view);
            session.spawn_bash_activity_refresh();
            for epoch in [in_flight, session.bash_list_epoch] {
                session.apply_bash_activity(
                    crate::session_ui::bash::BashActivityUpdate::List {
                        session: session.active_session_id.clone(),
                        epoch,
                        data: teardown_shell(),
                    },
                    &mut view,
                );
                assert_eq!(session.activity_dock_state().shells, Vec::<String>::new());
            }
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open and close complete within ten seconds");
    }

    /// An attach after a close lists the attached session's shells again.
    #[tokio::test]
    async fn an_attach_after_a_close_renders_its_shells() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("reopen.sock");
            let (mut session, server) = mock_session_with_capabilities(
                &socket,
                mpsc::unbounded_channel().0,
                &["kernel_bash_activity"],
            )
            .await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            close_active_session(&mut session, &mut view);
            session.attach_session("s1", DockFold::Held).await.unwrap();
            session.apply_bash_activity(
                crate::session_ui::bash::BashActivityUpdate::List {
                    session: session.active_session_id.clone(),
                    epoch: session.bash_list_epoch,
                    data: teardown_shell(),
                },
                &mut view,
            );
            assert_eq!(session.activity_dock_state().shells.len(), 1);
            drop(session);
            server.abort();
        })
        .await
        .expect("mock session open, close and re-attach complete within ten seconds");
    }

    #[tokio::test]
    async fn an_attach_summary_model_fallback_warns_at_the_session_open() {
        tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("fallback.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7},\"serverCapabilities\":[],\"clientId\":\"mock\"}\n").await.unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let kind = request["command"]["type"].as_str().unwrap();
                let data = match kind {
                    "attach" => json!({
                        "activeSessionId": "s1", "snapshot": {
                            "activeSessionId": "s1",
                            "summary": {
                                "id": "s1", "cwd": "/tmp",
                                "modelFallbackMessage":
                                    "Default model prime-inference/internal/glm-5.3-fast is not available. Using prime-inference/z-ai/glm-5.3",
                            },
                            "state": {"sessionId": "s1", "cwd": "/tmp", "isStreaming": false},
                            "messages": [], "lastEventSequence": 0,
                        }, "replay": {"status": "complete", "toSequence": 0},
                        "lastEventSequence": 0,
                    }),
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
        let mut options =
            crate::interactive::tests::options(crate::interactive::ModelSelection::default());
        options.socket_path = socket.clone();
        options.session = SessionSelection::Attach("s1".to_string());
        let (client, _events) = DaemonClient::connect(&socket).await.unwrap();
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
                command_outcomes: mpsc::unbounded_channel().0,
            },
            mpsc::unbounded_channel().0,
        )
        .await
        .unwrap();
        let mut view = AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ));
        session.rebuild_view(&mut view, &RebuildKind::Rebind);
        let warnings: Vec<String> = view
            .chat
            .iter()
            .filter_map(|entry| match entry {
                ChatEntry::Status { text, kind } if *kind == crate::chat::StatusKind::Warning => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            warnings,
            vec!["\u{26a0} Default model prime-inference/internal/glm-5.3-fast is not available. Using prime-inference/z-ai/glm-5.3".to_string()],
            "the startup fallback warns once at the open"
        );
        session.rebuild_view(&mut view, &RebuildKind::Resync);
        assert!(
            view.chat
                .iter()
                .all(|entry| !matches!(entry, ChatEntry::Status { kind: crate::chat::StatusKind::Warning, .. })),
            "a second rebuild adds no second warning"
        );
        drop(session);
        server.abort();
        }).await.expect("mock session open, warning rebuild complete within ten seconds");
    }

    #[tokio::test]
    async fn failed_set_theme_restores_settings_menu_row_and_painted_theme() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("theme-fail.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            session.client_settings = Some(std::sync::Arc::new(
                crate::client_settings::ThemeStubSettings::new(
                    Some("dark"),
                    crate::theme::ThemeLoadContext::default(),
                )
                .with_failing_set_theme(),
            ));
            let expected_theme =
                crate::theme::Theme::builtin("dark", crate::theme::ColorMode::TrueColor);
            let mut view = AgentView::new(expected_theme.clone());
            session.open_settings_menu(&mut view).await;

            // Simulate the submenu having previewed and set the row to the rejected choice.
            view.theme = crate::theme::Theme::builtin("light", crate::theme::ColorMode::TrueColor);
            if let Some(Overlay::Settings(menu)) = &mut view.overlay {
                menu.set_row_current("theme", "light");
            }
            session.theme_preview_active = true;

            session
                .apply_settings_change("theme", "light", &mut view)
                .await;

            assert!(!session.theme_preview_active);
            assert_eq!(view.theme.name, "dark");
            let row_current = match &view.overlay {
                Some(Overlay::Settings(menu)) => menu.row_current("theme").map(str::to_string),
                _ => None,
            };
            assert_eq!(row_current.as_deref(), Some("dark"));

            drop(session);
            server.abort();
        })
        .await
        .expect("failed set_theme test completes within ten seconds");
    }

    #[tokio::test]
    async fn program_status_preserves_run_states_and_reports_blocking_overlays() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("status.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));

            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Idle
            );

            session.run_state = RunState::Running;
            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Working
            );

            let mut panel = crate::auth_panel::AuthPanel::new("Login");
            panel.show_auth_url("https://example.com/".into(), None);
            view.overlay = Some(Overlay::AuthPanel(panel));
            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Blocked(crate::program_status::BlockedKind::Auth)
            );
            view.overlay = None;
            session.run_state = RunState::Idle;
            session.settled = Some(crate::program_status::Status::Done);
            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Done
            );

            view.overlay = Some(Overlay::Confirm {
                panel: crate::confirm::ConfirmPanel::yes_no("Import session", "Replace current?"),
                pending: crate::session_ui::PendingConfirm::Update,
            });
            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Blocked(
                    crate::program_status::BlockedKind::Permission
                )
            );
            view.overlay = None;
            assert_eq!(
                session.program_status(&view),
                crate::program_status::Status::Done
            );

            drop(session);
            server.abort();
        })
        .await
        .expect("program_status test completes within ten seconds");
    }

    /// Real provider usage on streaming `message_update` and settled `message_end`
    /// updates the tray context gauge immediately mid-turn (even right after a
    /// compaction cleared it), while zero/error/aborted frames never fabricate an
    /// estimate or overwrite it.
    #[tokio::test]
    async fn live_assistant_usage_updates_tray_context_mid_turn_after_compaction() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("live-ctx.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            // Seed pre-compaction context via stats.
            session.apply_session_stats(&serde_json::json!({
                "contextUsage": { "tokens": 180_000, "contextWindow": 1_000_000, "percent": 18.0 }
            }));
            session.rebuild_tray(&mut view);
            assert_eq!(
                view.chrome.context,
                Some(crate::chrome::ContextUsage {
                    tokens: 180_000,
                    context_window: 1_000_000,
                })
            );

            // Compaction hides context immediately while preserving context_window.
            session.apply_update(
                crate::snapshot::TurnUpdate::CompactionEnd {
                    reason: "manual".to_string(),
                    result: Some(serde_json::json!({
                        "summary": "compacted",
                        "tokensBefore": 180_000
                    })),
                    custom_instructions: None,
                    aborted: false,
                    error_message: None,
                    error_severity: None,
                    will_retry: false,
                },
                &mut view,
            );
            assert_eq!(view.chrome.context, None);
            assert_eq!(session.context_window, Some(1_000_000));

            // Streaming update with zero usage keeps tray hidden (no estimate).
            session.apply_update(
                crate::snapshot::TurnUpdate::AssistantMessage {
                    message: serde_json::json!({
                        "role": "assistant",
                        "content": [{ "type": "thinking", "thinking": "hmm" }],
                        "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0 }
                    }),
                    streaming: true,
                    stream_event: Some(serde_json::json!({ "type": "thinking_start" })),
                },
                &mut view,
            );
            assert_eq!(view.chrome.context, None);

            // First streaming update carrying real provider usage (e.g. Anthropic message_start)
            // populates the tray immediately mid-turn.
            session.apply_update(
                crate::snapshot::TurnUpdate::AssistantMessage {
                    message: serde_json::json!({
                        "role": "assistant",
                        "content": [{ "type": "thinking", "thinking": "checking" }],
                        "usage": { "input": 1_200, "output": 1, "cacheRead": 42_000, "cacheWrite": 800, "totalTokens": 44_001 }
                    }),
                    streaming: true,
                    stream_event: Some(serde_json::json!({ "type": "thinking_delta" })),
                },
                &mut view,
            );
            assert_eq!(
                view.chrome.context,
                Some(crate::chrome::ContextUsage {
                    tokens: 44_001,
                    context_window: 1_000_000,
                })
            );

            // First settled tool-call assistant message updates tray to final step usage.
            session.apply_update(
                crate::snapshot::TurnUpdate::AssistantMessage {
                    message: serde_json::json!({
                        "role": "assistant",
                        "stopReason": "toolUse",
                        "content": [{ "type": "toolCall", "id": "t1", "name": "python_repl", "arguments": { "code": "1" } }],
                        "usage": { "input": 1_200, "output": 350, "cacheRead": 42_000, "cacheWrite": 800, "totalTokens": 44_350 }
                    }),
                    streaming: false,
                    stream_event: None,
                },
                &mut view,
            );
            assert_eq!(
                view.chrome.context,
                Some(crate::chrome::ContextUsage {
                    tokens: 44_350,
                    context_window: 1_000_000,
                })
            );

            // An error/aborted assistant message must not clobber the valid tray usage.
            session.apply_update(
                crate::snapshot::TurnUpdate::AssistantMessage {
                    message: serde_json::json!({
                        "role": "assistant",
                        "stopReason": "error",
                        "content": [],
                        "usage": { "totalTokens": 1 }
                    }),
                    streaming: false,
                    stream_event: None,
                },
                &mut view,
            );
            assert_eq!(
                view.chrome.context,
                Some(crate::chrome::ContextUsage {
                    tokens: 44_350,
                    context_window: 1_000_000,
                })
            );

            drop(session);
            server.abort();
        })
        .await
        .expect("live context test completes within ten seconds");
    }

    #[tokio::test]
    async fn clicking_the_follow_hint_resumes_following_output() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("follow-click.sock");
            let (mut session, server) = mock_session(&socket, mpsc::unbounded_channel().0).await;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));
            view.overlay = None;
            for i in 0..30 {
                view.push(crate::session::TranscriptItem::UserMessage {
                    text: format!("message {i}"),
                });
                view.push(crate::session::TranscriptItem::Assistant {
                    blocks: vec![crate::chat::MessageBlock::Text(format!("reply {i}"))],
                    has_tool_calls: false,
                });
            }
            let _ = view.render_frame(80, 24);
            view.scroll_by(-(view.page_size() as isize));
            assert!(!view.is_following());
            let _ = view.render_frame(80, 24);

            let hint = view
                .click
                .follow_hint
                .clone()
                .expect("follow hint click region present");
            let press = crate::mouse::MouseEvent {
                button: crate::mouse::BUTTON_LEFT,
                x: u16::try_from(hint.cols.start + 1).expect("col fits u16"),
                y: u16::try_from(hint.screen_row + 1).expect("row fits u16"),
                press: true,
                motion: false,
                shift: false,
                alt: false,
                ctrl: false,
            };
            session.record_pressed_click(&view, &press);
            assert_eq!(
                session.pressed_click,
                Some(crate::click_dispatch::PressedClick {
                    row: hint.screen_row,
                    action: crate::view::click::ClickAction::FollowViewport,
                })
            );
            assert!(session.dispatch_plain_click(&mut view, hint.screen_row));
            assert!(
                view.is_following(),
                "clicking follow hint must resume following"
            );
            assert!(session.dirty);
            drop(session);
            server.abort();
        })
        .await
        .expect("follow-hint click test completes within ten seconds");
    }
}
