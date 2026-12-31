//! The `/tree` and `/fork` selectors and the tree navigation, `/clone`, and
//! the session resume/list/switch surfaces.
use super::{
    anyhow, info_commands, key_event_to_id, AgentView, DaemonClient, DaemonCommand, DockFold,
    Duration, InfoContent, InteractiveOptions, KeyEvent, Map, Overlay, RebuildKind, Result,
    SessionSelection, SessionUi, TreeSelector, TreeSelectorAction, UserMessageSelector,
    UserMessageSelectorAction, Value, UI_REQUEST_TIMEOUT_MS,
};
use pa_types::daemon::DaemonSessionLifecycle;

impl SessionUi {
    // Session-tree navigation (/tree, /fork, /clone)

    /// Open the `/tree` selector over the session tree off the UI loop; `initial_selected`
    /// re-opens with the previous selection after a cancelled branch summary.
    pub(super) fn open_tree_selector(&mut self, initial_selected: Option<String>) {
        let client = self.client.clone();
        let request = DaemonCommand::GetSessionTree {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        self.run_off_loop("Loading the session tree…", async move {
            let tree = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match tree {
                Ok(data) => ui.mount_tree_selector(&data, initial_selected.as_deref(), view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    fn mount_tree_selector(
        &mut self,
        data: &Value,
        initial_selected: Option<&str>,
        view: &mut AgentView,
    ) {
        if data
            .get("flatNodes")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            self.note("No entries in session", view);
            return;
        }
        match TreeSelector::new(
            data,
            view.terminal_rows(),
            self.branch_summary_skip_prompt,
            self.tree_filter_mode,
        ) {
            Some(mut selector) => {
                selector.set_initial_selection(initial_selected);
                view.overlay = Some(Overlay::Tree(selector));
            }
            None => self.note("No entries in session", view),
        }
        self.dirty = true;
    }

    /// One key press while the tree selector is open.
    pub(super) fn handle_tree_selector_key(&mut self, key: KeyEvent, view: &mut AgentView) {
        let Some(id) = key_event_to_id(&key) else {
            return;
        };
        let action = {
            let Some(Overlay::Tree(selector)) = view.overlay.as_mut() else {
                return;
            };
            let kb = view.editor.keybindings();
            selector.handle_key(kb, &id)
        };
        match action {
            TreeSelectorAction::None => {}
            TreeSelectorAction::Cancel => {
                view.overlay = None;
            }
            TreeSelectorAction::LabelChange { entry_id, label } => {
                let client = self.client.clone();
                let request = DaemonCommand::SetSessionEntryLabel {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    entry_id: entry_id.clone(),
                    label: label.clone(),
                    rest: Map::default(),
                };
                self.run_off_loop("Saving the label…", async move {
                    let saved = super::ui_request(&client, request).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| match saved {
                        Ok(_) => {
                            if let Some(Overlay::Tree(selector)) = view.overlay.as_mut() {
                                selector.update_label(&entry_id, label.as_deref());
                            }
                        }
                        Err(error) => ui.note(&format!("{error:#}"), view),
                    }
                });
            }
            TreeSelectorAction::Navigate {
                target_id,
                summarize,
                custom_instructions,
            } => {
                // Selecting the current leaf is a no-op.
                let leaf = match view.overlay.take() {
                    Some(Overlay::Tree(selector)) => selector.current_leaf_id().map(str::to_string),
                    _ => None,
                };
                if leaf.as_deref() == Some(target_id.as_str()) {
                    self.note("Already at this point", view);
                    self.dirty = true;
                    return;
                }
                self.navigate_tree(target_id, summarize, custom_instructions);
            }
        }
        self.dirty = true;
    }

    /// Move the branch off the UI loop. With `summarize` the daemon runs an LLM branch summary
    /// first: the cancel keys abort it, and the aborted reply re-opens the selector.
    fn navigate_tree(
        &mut self,
        target_id: String,
        summarize: bool,
        custom_instructions: Option<String>,
    ) {
        let client = self.client.clone();
        let request = DaemonCommand::NavigateTree {
            id: None,
            active_session_id: self.active_session_id.clone(),
            target_id: target_id.clone(),
            summarize: Some(summarize),
            custom_instructions,
            replace_instructions: None,
            label: None,
            rest: Map::default(),
        };
        let work = async move {
            let result = client.request_ok(request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| {
                ui.fold_navigation(result, target_id, view);
            }
        };
        if summarize {
            let abort = DaemonCommand::AbortBranchSummary {
                id: None,
                active_session_id: self.active_session_id.clone(),
                rest: Map::default(),
            };
            self.run_off_loop_abortable("Summarizing the branch… (Esc to cancel)", abort, work);
        } else {
            self.run_off_loop("Navigating…", work);
        }
    }

    fn fold_navigation(&mut self, result: Result<Value>, target_id: String, view: &mut AgentView) {
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                self.note(&format!("{error:#}"), view);
                return;
            }
        };
        if data.get("aborted").and_then(Value::as_bool) == Some(true) {
            // The branch summary was cancelled: re-open with the same selection.
            self.note("Branch summarization cancelled", view);
            self.open_tree_selector(Some(target_id));
            return;
        }
        if data.get("cancelled").and_then(Value::as_bool) == Some(true) {
            self.note("Navigation cancelled", view);
            return;
        }
        let editor_text = data
            .get("editorText")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.spawn_transcript_rebuild(view, move |ui, view| {
            // A user-message target re-enters its text in the editor when it is empty.
            if let Some(editor_text) = editor_text {
                if view.editor.get_text().trim().is_empty() {
                    view.editor.set_text(&editor_text);
                }
            }
            ui.note("Navigated to selected point", view);
        });
    }

    /// Open the `/fork` selector over the session's user messages, off the UI loop.
    pub(super) fn open_fork_selector(&mut self) {
        let client = self.client.clone();
        let request = DaemonCommand::GetUserMessagesForForking {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        };
        self.run_off_loop("Loading messages…", async move {
            let messages = super::ui_request(&client, request).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match messages {
                Ok(data) => ui.mount_fork_selector(&data, view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    fn mount_fork_selector(&mut self, data: &Value, view: &mut AgentView) {
        let messages: Vec<crate::user_message_selector::UserMessageItem> = data
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| {
                        Some(crate::user_message_selector::UserMessageItem {
                            id: message.get("entryId")?.as_str()?.to_string(),
                            text: message.get("text")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if messages.is_empty() {
            self.note("No messages to fork from", view);
            return;
        }
        view.overlay = Some(Overlay::Fork(UserMessageSelector::new(messages)));
        self.dirty = true;
    }

    /// One key press while the fork selector is open.
    pub(super) fn handle_fork_selector_key(&mut self, key: KeyEvent, view: &mut AgentView) {
        let Some(id) = key_event_to_id(&key) else {
            return;
        };
        let action = {
            let Some(Overlay::Fork(selector)) = view.overlay.as_mut() else {
                return;
            };
            let kb = view.editor.keybindings();
            selector.handle_key(kb, &id)
        };
        match action {
            UserMessageSelectorAction::Select(entry_id) => {
                view.overlay = None;
                let client = self.client.clone();
                let active_session_id = self.active_session_id.clone();
                let replaced_file = self.session_file.clone();
                self.run_off_loop("Forking…", async move {
                    let forked = fork_request(&client, active_session_id, entry_id, None).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| {
                        ui.fold_fork(forked, replaced_file.as_deref(), view, |_, _| {});
                    }
                });
            }
            UserMessageSelectorAction::Cancel => {
                view.overlay = None;
            }
            UserMessageSelectorAction::None => {}
        }
        self.dirty = true;
    }

    /// Fold a fork reply: the worker copied the path into a new session and switched to it, so
    /// the transcript rebuilds; `then` runs after the fork's own note. `replaced_file` is the
    /// saved file the fork started from.
    fn fold_fork<F>(
        &mut self,
        forked: Result<Value>,
        replaced_file: Option<&str>,
        view: &mut AgentView,
        then: F,
    ) where
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        let data = match forked {
            Ok(data) => data,
            Err(error) => {
                self.note(&format!("fork failed: {error:#}"), view);
                return;
            }
        };
        if data.get("cancelled").and_then(Value::as_bool) == Some(true) {
            return;
        }
        self.forget_replaced_session_file(replaced_file);
        let selected_text = data
            .get("selectedText")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.spawn_transcript_rebuild(view, move |ui, view| {
            view.editor
                .set_text(selected_text.as_deref().unwrap_or_default());
            ui.note("Forked to new session", view);
            then(ui, view);
        });
    }

    /// A whole-session replacement (fork, import) landed: the replacement's roster delta supplies
    /// its new saved file. The delta can fold while the request is in flight, so only a target
    /// still naming the replaced file clears.
    pub(super) fn forget_replaced_session_file(&mut self, replaced_file: Option<&str>) {
        if self.session_file.as_deref() == replaced_file {
            self.session_file = None;
            self.resume_changed = true;
        }
    }

    /// `/clone`: fork at the current leaf, off the UI loop. The client tracks no live leaf (its
    /// transcript window keeps the attach-time one), so the connection state's `leafId` names it —
    /// one state read instead of the whole session tree.
    pub(super) fn handle_clone_command(&mut self) {
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        let replaced_file = self.session_file.clone();
        self.run_off_loop("Cloning…", async move {
            let leaf = super::ui_request(
                &client,
                DaemonCommand::GetConnectionState {
                    id: None,
                    active_session_id: active_session_id.clone(),
                    rest: Map::default(),
                },
            )
            .await
            .map(|state| {
                state
                    .get("leafId")
                    .and_then(Value::as_str)
                    .filter(|leaf| !leaf.is_empty())
                    .map(str::to_string)
            });
            let forked = match leaf {
                Ok(Some(leaf_id)) => Ok(Some(
                    fork_request(
                        &client,
                        active_session_id,
                        leaf_id,
                        Some(pa_types::daemon::ForkPosition::At),
                    )
                    .await,
                )),
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            move |ui: &mut SessionUi, view: &mut AgentView| match forked {
                Ok(Some(forked)) => {
                    ui.fold_fork(forked, replaced_file.as_deref(), view, |ui, view| {
                        ui.note("Cloned to new session", view);
                    });
                }
                Ok(None) => ui.note("Nothing to clone yet", view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// `/resume <selector>`: a session file path, an `<id>.jsonl` under the
    /// sessions dir, or a live daemon session id (attach).
    pub(super) fn resolve_resume_selector(&self, selector: &str) -> Option<SessionSelection> {
        let selector = selector.trim();
        if selector.is_empty() {
            return None;
        }
        let path = std::path::Path::new(selector);
        if path.is_file() {
            return Some(SessionSelection::Resume(path.to_path_buf()));
        }
        if let Some(dir) = &self.session_dir {
            let candidate = dir.join(format!("{selector}.jsonl"));
            if candidate.is_file() {
                return Some(SessionSelection::Resume(candidate));
            }
        }
        Some(SessionSelection::Attach(selector.to_string()))
    }

    /// Options for `/new`: same socket, cwd, persistence, and script seam as
    /// the original run.
    pub(super) fn create_options(&self) -> InteractiveOptions {
        InteractiveOptions {
            socket_path: self.client.socket_path().to_path_buf(),
            cwd: self.cwd.clone(),
            session_dir: self.session_dir.clone(),
            script_path: self.script_path.clone(),
            model_selection: self.model_selection.clone(),
            model_catalog: self.model_catalog.clone(),
            model_configured_providers: self.model_configured_providers.clone(),
            model_recent_models: self.model_recent_models.clone(),
            default_thinking_level: self.default_thinking_level.clone(),
            no_session: false,
            session: SessionSelection::New,
            initial_message: None,
            telemetry_disabled: self.telemetry_disabled,
            theme: String::new(),
            code_block_indent: self.code_block_indent.clone(),
            mermaid_mode: self.mermaid_mode,
            show_images: self.show_images,
            fullscreen_mouse: self.fullscreen_mouse,
            tree_filter_mode: self.tree_filter_mode.wire_name().to_string(),
            branch_summary_skip_prompt: self.branch_summary_skip_prompt,
            version: String::new(),
            onboarding: None,
            client_auth: self.client_auth.clone(),
            traces: self.traces.clone(),
            provider_auth: self.provider_auth.clone(),
            update_commands: self.update_commands.clone(),
            telemetry: self.telemetry.clone(),
            keybindings: self.keybindings.clone(),
            // The `/new` run keeps this process's stash store: a draft stashed for the fresh
            // session survives into the next chat view that binds it.
            prompt_stash: self.prompt_stash.clone(),
            // `/new` starts a fresh root session: no depth label.
            session_rlm_depth: None,
            session_has_children: false,
            restore_dock_focus: false,
            client_settings: self.client_settings.clone(),
        }
    }

    /// `/list`: the live sessions off the UI loop, rendered into the info panel on the loop.
    pub(super) fn refresh_list(&mut self) {
        let client = self.client.clone();
        self.run_off_loop("Listing sessions…", async move {
            let listed = super::ui_request(
                &client,
                DaemonCommand::List {
                    id: None,
                    all: None,
                    cwd: None,
                    session_dir: None,
                    include_client_owned: None,
                    rest: Map::default(),
                },
            )
            .await;
            move |ui: &mut SessionUi, view: &mut AgentView| match listed {
                Ok(data) => ui.show_list(&data, view),
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    fn show_list(&mut self, data: &Value, view: &mut AgentView) {
        let sessions = data
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.list_rows = sorted_session_rows(sessions);
        let sessions = &self.list_rows;
        // The listing renders in the read-only info panel (the operator's 2026-09-26 directive);
        // `/switch <n|id>` still resolves against the same cached rows.
        let raw = |text: String| vec![info_commands::ClientSpan { text, color: None }];
        let mut rows = vec![raw("live sessions:".to_string())];
        if sessions.is_empty() {
            rows.push(raw("  (none)".to_string()));
        }
        for (index, row) in sessions.iter().enumerate() {
            let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
            let current = if id == self.active_session_id {
                "*"
            } else {
                " "
            };
            let name = row
                .get("sessionName")
                .and_then(Value::as_str)
                .or_else(|| row.get("sessionId").and_then(Value::as_str))
                .unwrap_or_default();
            let activity = row
                .get("activity")
                .and_then(Value::as_str)
                .unwrap_or("idle");
            let cwd = row.get("cwd").and_then(Value::as_str).unwrap_or_default();
            rows.push(raw(format!(
                "{current} {}. {name} ({id}) {activity} {cwd}",
                index + 1
            )));
        }
        rows.push(raw("switch with /switch <n|id>".to_string()));
        self.open_info_panel(view, Some("Sessions".to_string()), InfoContent::Rows(rows));
        self.track_menu_opened("list", "command");
    }

    /// `/switch`: resolve the argument against the cached `/list` rows (1-based
    /// index or session id), then reattach.
    pub(super) fn switch_to(&mut self, target: &str, view: &mut AgentView) {
        let id = match target.parse::<usize>() {
            Ok(index) => self
                .list_rows
                .get(index.wrapping_sub(1))
                .and_then(|row| row.get("id").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| target.to_string()),
            Err(_) => target.to_string(),
        };
        if id == self.active_session_id {
            self.note("already attached to that session", view);
            return;
        }
        // The draft in the editor belongs to the session being left: stash it as that session's
        // restore-on-reopen head so the switch lands on an empty prompt.
        self.stash_draft_for_switch(view);
        let attach = self.attach_request(DockFold::FirstFrame);
        self.run_off_loop(format!("Switching to session {id}…"), async move {
            let fetched = attach.fetch(&id).await;
            move |ui: &mut SessionUi, view: &mut AgentView| match fetched {
                Ok(fetched) => {
                    ui.fold_attach(fetched, DockFold::FirstFrame);
                    // The switched-to session's context usage rode the
                    // attach snapshot.
                    ui.rebuild_view(view, &RebuildKind::Rebind);
                    ui.note(&format!("switched to session {id}"), view);
                    // The switched-to session's own restore head lands after the switch note, so
                    // the restore status is the row the back-to-back rewrite keeps. Only an auto
                    // restore-on-open head lands here — a manually stashed draft waits for its own
                    // key.
                    ui.restore_prompt_stash_if_editor_empty(view, true);
                }
                Err(error) => {
                    ui.note(&format!("switch to {id} failed: {error:#}"), view);
                }
            }
        });
    }
}

/// The worker copies the path from `entry_id` into a new session and switches to it.
async fn fork_request(
    client: &DaemonClient,
    active_session_id: String,
    entry_id: String,
    position: Option<pa_types::daemon::ForkPosition>,
) -> Result<Value> {
    super::request_within(
        client,
        Duration::from_millis(UI_REQUEST_TIMEOUT_MS * 3),
        DaemonCommand::Fork {
            id: None,
            active_session_id,
            entry_id,
            position,
            rest: Map::default(),
        },
    )
    .await
}

/// The terminal's current column count; 80 when the size is unavailable.
pub(super) fn terminal_columns() -> usize {
    crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize)
}

/// Most recently active first (missing activity timestamps last), so
/// `/switch <n>` targets are stable between `/list` renders.
fn sorted_session_rows(mut sessions: Vec<Value>) -> Vec<Value> {
    let activity_of = |row: &Value| -> String {
        row.get("lastActivityAt")
            .or_else(|| row.get("modified"))
            .or_else(|| row.get("created"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    sessions.sort_by(|left, right| {
        let (left, right) = (activity_of(left), activity_of(right));
        if left.is_empty() && right.is_empty() {
            return std::cmp::Ordering::Equal;
        }
        if left.is_empty() {
            return std::cmp::Ordering::Greater;
        }
        if right.is_empty() {
            return std::cmp::Ordering::Less;
        }
        right.cmp(&left)
    });
    sessions
}

/// Send a `create` command and return the new session's active id.
pub(super) async fn create_session(
    client: &DaemonClient,
    options: &InteractiveOptions,
    selection: Option<&SessionSelection>,
) -> Result<String> {
    let session_path = match selection {
        Some(SessionSelection::Resume(path)) => Some(path.to_string_lossy().to_string()),
        Some(
            SessionSelection::New | SessionSelection::NewChild { .. } | SessionSelection::Attach(_),
        )
        | None => None,
    };
    // The create consumes the path; a refusal needs it again for the
    // descriptive error.
    let refused_path = session_path.clone();
    // The client's Herdr pane identity (the allowlisted `HERDR_*` env this
    // process runs with, e.g. inside a Herdr-managed pane) travels on the
    // create ONLY: the session it creates reports for THIS pane, whatever
    // tab the daemon booted in (attach adopts-if-absent instead — never
    // rebinds). The interactive TUI additionally forwards the detected
    // inline image protocol under `PA_CLIENT_IMAGE_PROTOCOL` so a daemon
    // booted from `launchd` or another terminal never leaks its stale
    // `TERM_PROGRAM` into the session's dynamic prompt.
    let client_env = {
        let image_protocol = crate::terminal_image::detect_image_protocol().as_env_value();
        let env = pa_types::daemon::herdr_env::collect_client_env(|key| {
            if key == pa_types::daemon::herdr_env::PA_CLIENT_IMAGE_PROTOCOL_KEY {
                Some(image_protocol.to_string())
            } else {
                std::env::var(key).ok()
            }
        });
        (!env.is_empty()).then_some(env)
    };
    // TS main.ts `launchEnv` (:1092): the client's own environment
    // travels on the create so the session's worker runs in the
    // environment of the terminal that opened it, not the daemon's
    // boot environment.
    let launch_env = {
        let env = pa_types::daemon::launch_env::collect_process_launch_env();
        (!env.is_empty()).then_some(env)
    };
    let data = match client
        .request_ok(DaemonCommand::Create {
            id: None,
            session_path,
            // `continueRecent` stays absent (TS wire shape — the supervisor refuses
            // it).
            continue_recent: None,
            no_session: options.no_session.then_some(true),
            name: None,
            config: Some(options.create_config()),
            telemetry_disabled: options.telemetry_disabled.filter(|disabled| *disabled),
            runtime_metadata: None,
            // TS `clientOwned: parsed.noSession`: only a noSession
            // create is client-owned.
            lifecycle: options
                .no_session
                .then_some(DaemonSessionLifecycle::ClientOwned),
            // The client's Herdr pane identity travels on the create.
            env: client_env,
            launch_env,
            rest: Map::default(),
        })
        .await
    {
        Ok(data) => data,
        Err(error) => {
            return Err(describe_session_open_failure(client, error, refused_path).await);
        }
    };
    data.get("activeSessionId")
        .or_else(|| data.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the daemon did not report a session id for the new session"))
}

/// A create refusal for an owned session file names the holder and the next steps instead of
/// stopping at the bare lease id; any other failure propagates unchanged.
async fn describe_session_open_failure(
    client: &DaemonClient,
    error: anyhow::Error,
    session_path: Option<String>,
) -> anyhow::Error {
    // Only a typed daemon rejection decorates, and the RAW rejection message is what gets decorated
    // — the typed wrapper's display adds the framing prefix exactly once.
    let Some((rejected, error_info)) = error
        .downcast_ref::<crate::daemon_client::RequestRejected>()
        .map(|rejected| (rejected.message.clone(), rejected.error_info.clone()))
    else {
        return error;
    };
    let Some(owner) = crate::session_open_error::owner_from_refusal(&rejected) else {
        return error;
    };
    let Some(path) = session_path.map(std::path::PathBuf::from) else {
        return error;
    };
    // The live-roster probe is best-effort and BOUNDED: a stalled `list` must
    // not hold the refusal — the startup hands off to the agents view promptly.
    let rows: Vec<Value> = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.request_ok(DaemonCommand::List {
            id: None,
            all: None,
            cwd: None,
            session_dir: None,
            include_client_owned: None,
            rest: Map::default(),
        }),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .map(|data| crate::session_open_error::roster_rows(&data).to_vec())
    .unwrap_or_default();
    // The path-keyed lookup first; the refusal's own holder id is the
    // fallback (a relative resume path can miss the canonical row).
    let holder = crate::session_open_error::holder_from_roster(&rows, &path)
        .or_else(|| crate::session_open_error::holder_by_id(&rows, &owner));
    // The daemon's ORIGINAL refusal line stays verbatim and the holder guidance rides the same
    // line: the agents-view handoff renders the notice on a single status line.
    let message =
        crate::session_open_error::decorate_interactive_refusal(&rejected, holder, &owner);
    // The refusal stays a typed `RequestRejected`: `is_daemon_rejection` keeps classifying it (the
    // open hands off to the agents view with the notice instead of exiting).
    anyhow::Error::new(crate::daemon_client::RequestRejected {
        command: "create".to_string(),
        message,
        // The typed refusal info rides unchanged (an `update_restarting` refusal
        // never reaches this decorator: `owner_from_refusal` passes it through).
        error_info,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    fn view() -> AgentView {
        AgentView::new(crate::theme::Theme::builtin(
            "prime",
            crate::theme::ColorMode::TrueColor,
        ))
    }

    /// A summarizing navigation runs off the UI loop: while it is in flight Esc sends
    /// `abort_branch_summary` (other keys stay queued), and the aborted reply re-opens the tree.
    #[tokio::test(flavor = "multi_thread")]
    async fn esc_aborts_a_summarizing_navigation_and_reopens_the_tree() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("tree.sock");
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let recorded = sent.clone();
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                mpsc::unbounded_channel().0,
                &[],
                move |kind, _| {
                    recorded.lock().unwrap().push(kind.to_string());
                    match kind {
                        "navigate_tree" => Some(json!({"aborted": true})),
                        "get_session_tree" => Some(json!({
                            "flatNodes": [{"entry": {
                                "type": "message", "id": "r", "parentId": null,
                                "timestamp": "2024-01-01T00:00:00.000Z",
                                "message": {"role": "user", "content": "r", "timestamp": 0},
                            }}],
                            "leafId": "r",
                        })),
                        _ => None,
                    }
                },
            )
            .await;
            let (outcomes_tx, mut outcomes) = mpsc::unbounded_channel();
            session.command_outcomes = outcomes_tx;
            let mut view = view();

            session.navigate_tree("r".to_string(), true, None);
            assert!(session.command_in_flight());
            let typed = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
            assert!(
                !session.cancels_command(&typed, &view),
                "a typed key stays queued behind the command"
            );
            let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            assert!(session.cancels_command(&esc, &view));
            session.cancel_command();

            let outcome = outcomes.recv().await.unwrap();
            session.apply_command_outcome(outcome, &mut view);
            assert!(view.chat.iter().any(|entry| matches!(
                entry,
                crate::chat::ChatEntry::Status { text, .. } if text.contains("Branch summarization cancelled")
            )));
            assert!(session.command_in_flight(), "the tree re-opens off the loop");
            let outcome = outcomes.recv().await.unwrap();
            session.apply_command_outcome(outcome, &mut view);
            assert!(!session.command_in_flight());
            assert!(matches!(view.overlay, Some(Overlay::Tree(_))));

            // The abort is fire-and-forget: wait for the server to record it.
            while !sent.lock().unwrap().iter().any(|kind| kind == "abort_branch_summary") {
                tokio::task::yield_now().await;
            }
            drop(session);
            server.abort();
        })
        .await
        .expect("the navigation, abort, and re-open complete within ten seconds");
    }

    /// A command without an abort ignores the cancel keys: they replay after it folds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plain_command_keeps_the_cancel_keys_queued() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("fork.sock");
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                mpsc::unbounded_channel().0,
                &[],
                |_, _| None,
            )
            .await;
            let (outcomes_tx, mut outcomes) = mpsc::unbounded_channel();
            session.command_outcomes = outcomes_tx;
            let mut view = view();
            session.open_fork_selector();
            let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            assert!(!session.cancels_command(&esc, &view));
            let outcome = outcomes.recv().await.unwrap();
            session.apply_command_outcome(outcome, &mut view);
            assert!(!session.command_in_flight());
            assert!(view.chat.iter().any(|entry| matches!(
                entry,
                crate::chat::ChatEntry::Status { text, .. } if text.contains("No messages to fork from")
            )));
            drop(session);
            server.abort();
        })
        .await
        .expect("the fork selector open completes within ten seconds");
    }
}
