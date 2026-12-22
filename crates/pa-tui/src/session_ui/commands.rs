//! The slash-command ladder (`handle_slash`), the builtin client-command dispatch tail, the
//! command-catalog refresh/fold, and the shared connection-state read.
use super::{
    create_session, info_commands, terminal_columns, AgentView, AuthSelectorKind,
    CommandCatalogUpdate, DaemonCommand, DockFold, Duration, InfoContent, Map, Overlay,
    PendingConfirm, RebuildKind, Result, SessionUi, SlashCommandExecution, SlashCommandRegistry,
    StatusKind, SubmitBehavior, Value, UI_REQUEST_TIMEOUT_MS,
};

/// One landed `/name` reply, tagged with the session it renamed.
pub(crate) struct SessionNameNote {
    active_session_id: String,
    /// The `/name` submission this reply answers.
    epoch: u64,
    name: String,
    outcome: Result<(), String>,
}

impl SessionUi {
    /// Slash-command dispatch: builtin client commands without a UI report unavailability, session
    /// commands forward to the session, unknown commands get the suggestion error or pass through
    /// as a prompt; `behavior` passes through, so a slash-prefixed follow-up keeps its lane.
    pub(super) async fn handle_slash(
        &mut self,
        text: &str,
        behavior: SubmitBehavior,
        view: &mut AgentView,
    ) -> Result<()> {
        let registry = SlashCommandRegistry::builtin();
        let (name, args) = pa_types::slash_commands::parse_slash_command(text)
            .unwrap_or_else(|| (String::new(), String::new()));

        // A bare `/skill:<name>` never sends: the daemon's admission seam would hand the model the
        // expanded protocol as its only user message with no task attached.
        if name.starts_with("skill:") && args.trim().is_empty() {
            // The draft restores into the argument position: the next keystrokes
            // become the request.
            view.editor.set_text(&format!("{text} "));
            self.note(
                "add your request after the skill, e.g. /skill:prime-agent-release make a release of PR #2731",
                view,
            );
            return Ok(());
        }

        // Client-local commands this build implements (not TS builtins).
        match name.as_str() {
            "help" => {
                self.note(
                    "/help           this list\n/list           live sessions\n/switch <n|id>  switch to a session from /list\n/new            start a new session\n/exit           detach and exit",
                    view,
                );
                return Ok(());
            }
            "list" => {
                self.refresh_list();
                return Ok(());
            }
            "switch" => {
                if args.is_empty() {
                    self.note("usage: /switch <n|id> (run /list first)", view);
                } else {
                    self.switch_to(&args, view);
                }
                return Ok(());
            }
            "exit" => {
                self.exit_requested = true;
                return Ok(());
            }
            _ => {}
        }

        let Some(resolved) = registry.parse(text) else {
            // Oversized names are prompts; close typos get the suggestion error,
            // everything else passes through to the model.
            if name.chars().count() > 64 {
                return self.send_prompt(text, behavior, view);
            }
            let candidates = registry.suggestion_candidates();
            return match pa_types::slash_commands::find_slash_command_suggestion(&name, &candidates)
            {
                Some(suggestion) => {
                    self.note(
                        &format!("Unknown command: /{name}. Did you mean /{suggestion}?"),
                        view,
                    );
                    Ok(())
                }
                None => self.send_prompt(text, behavior, view),
            };
        };

        let command = registry
            .get(resolved.name)
            .expect("resolved name is builtin");
        // `agent command used` (TS `captureAgentCommandUsed`): one report
        // per submitted builtin, client and session commands alike, by its
        // canonical name, before the command runs.
        self.track_command_used(resolved.name);
        match command.execution {
            SlashCommandExecution::Session => self.send_prompt(text, behavior, view),
            SlashCommandExecution::Client => {
                self.dispatch_client_command(&resolved, text, view).await
            }
        }
    }

    /// Create a fresh session and rebind the view to it off the UI loop (the `/new` flow, shared
    /// with the `app.session.new` action); `then` continues on the rebound session.
    pub(super) fn start_new_session<F>(&mut self, then: F)
    where
        F: FnOnce(&mut SessionUi, &mut AgentView) + Send + 'static,
    {
        if let Some(refusal) = self.bot_refusal("new") {
            self.run_off_loop("", async move {
                move |ui: &mut SessionUi, view: &mut AgentView| ui.error_row(&refusal, view)
            });
            return;
        }
        let client = self.client.clone();
        let options = self.create_options();
        let attach = self.attach_request(DockFold::Fresh);
        self.run_off_loop("Starting a new session…", async move {
            let created = async {
                let id = create_session(&client, &options, None).await?;
                let fetched = attach.fetch(&id).await?;
                anyhow::Ok((id, fetched))
            }
            .await;
            move |ui: &mut SessionUi, view: &mut AgentView| match created {
                Ok((id, fetched)) => {
                    ui.fold_attach(fetched, DockFold::Fresh);
                    // The tray's context usage rode the attach snapshot: the
                    // rebuild copies it into the chrome without a stats round-trip.
                    ui.rebuild_view(view, &RebuildKind::Rebind);
                    // A new session starts with no draft and no prompt history (the submitted
                    // `/new` drains the draft already).
                    view.editor.clear_history();
                    view.editor.set_text("");
                    ui.note(&format!("started session {id}"), view);
                    ui.track_feature_outcome("new", "completed", None);
                    then(ui, view);
                }
                Err(error) => ui.error_row(&format!("{error:#}"), view),
            }
        });
    }

    /// `/new`'s optional name and first prompt, applied on the freshly rebound session: the
    /// rename lands before the prompt goes out, and a failed rename keeps the prompt in the
    /// editor instead of submitting it (TS `handleClearCommand`'s catch).
    fn finish_new_session(
        &mut self,
        options: crate::new_session_command::NewSessionCommand,
        view: &mut AgentView,
    ) {
        let Some(name) = options.name else {
            self.submit_new_session_prompt(options.prompt, view);
            return;
        };
        let client = self.client.clone();
        let request = self.set_session_name_command(&name);
        let prompt = options.prompt;
        self.run_off_loop("Naming the session…", async move {
            let outcome = super::ui_request(&client, request)
                .await
                .map(drop)
                .map_err(|error| format!("{error:#}"));
            move |ui: &mut SessionUi, view: &mut AgentView| {
                let renamed = outcome.is_ok();
                ui.apply_session_name_outcome(&name, outcome, view);
                if renamed {
                    ui.submit_new_session_prompt(prompt, view);
                } else if let Some(prompt) = prompt {
                    view.editor.set_text(&prompt);
                }
            }
        });
    }

    fn submit_new_session_prompt(&mut self, prompt: Option<String>, view: &mut AgentView) {
        let Some(prompt) = prompt else {
            return;
        };
        view.editor.add_to_history(&prompt);
        if let Err(error) = self.send_prompt(&prompt, SubmitBehavior::Steer, view) {
            self.error_row(&format!("{error:#}"), view);
        }
    }

    /// A builtin client command: only the implemented subset runs locally;
    /// the rest report unavailability.
    async fn dispatch_client_command(
        &mut self,
        resolved: &pa_types::slash_commands::ResolvedSlashCommand,
        text: &str,
        view: &mut AgentView,
    ) -> Result<()> {
        if let Some(refusal) = self.bot_refusal(resolved.name) {
            self.error_row(&refusal, view);
            return Ok(());
        }
        match resolved.name {
            // `/clear` stays the no-argument alias of `/new`.
            "new" if resolved.original_name == "clear" && !resolved.args.is_empty() => {
                self.note("Usage: /clear", view);
            }
            "new" => {
                // The raw suffix after the typed command name (TS parses
                // `text.slice(4)`): the leading separator and the verbatim
                // prompt survive, where the trimmed `resolved.args` would
                // lose them.
                let options = match crate::new_session_command::parse_new_session_command(
                    &text[1 + resolved.original_name.len()..],
                ) {
                    Ok(options) => options,
                    Err(message) => {
                        // The draft the submit drained restores next to the
                        // error row (TS `editor.setText(text)` + `showError`).
                        view.editor.set_text(text);
                        self.error_row(&message, view);
                        return Ok(());
                    }
                };
                self.start_new_session(move |ui, view| ui.finish_new_session(options, view));
            }
            // `/quit` detaches and exits (the session keeps running in the daemon).
            "quit" => {
                self.exit_requested = true;
            }
            "resume" => {
                if resolved.args.is_empty() {
                    self.open_agents_view = true;
                    self.exit_requested = true;
                } else {
                    match self.resolve_resume_selector(&resolved.args) {
                        Some(selection) => {
                            self.pending_selection = Some(selection);
                            self.exit_requested = true;
                        }
                        None => {
                            self.note(
                                &format!("could not resolve session \"{}\"", resolved.args),
                                view,
                            );
                        }
                    }
                }
            }
            // `/model` opens the model picker (menu-only: the TS inline-arg form is deliberately
            // removed — a partial + Tab opens the picker filtered instead).
            "model" => {
                if !resolved.args.trim().is_empty() {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /model (Tab filters the picker)", view);
                    return Ok(());
                }
                self.open_model_picker("");
                self.track_menu_opened("model", "command");
                self.track_feature_outcome("model", "initiated", None);
            }
            "effort" => {
                self.run_effort_command(resolved.args.clone());
            }
            "tree" => {
                if resolved.args.is_empty() {
                    self.track_feature_outcome("tree", "initiated", None);
                    self.open_tree_selector(None);
                } else {
                    self.note("Usage: /tree", view);
                }
            }
            "fork" => {
                if resolved.args.is_empty() {
                    self.track_feature_outcome("fork", "initiated", None);
                    self.open_fork_selector();
                } else {
                    self.note("Usage: /fork", view);
                }
            }
            "clone" => {
                if resolved.args.is_empty() {
                    self.track_feature_outcome("clone", "initiated", None);
                    self.handle_clone_command();
                } else {
                    self.note("Usage: /clone", view);
                }
            }
            "copy" => {
                if resolved.args.is_empty() {
                    self.handle_copy_command();
                } else {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /copy", view);
                }
            }
            // `/login` opens the providers selector (the full configuration menu
            // stays unported).
            "login" => {
                if resolved.args.is_empty() {
                    self.open_provider_auth(AuthSelectorKind::Login, view)
                        .await?;
                    self.track_feature_outcome("login", "initiated", None);
                } else {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /login", view);
                }
            }
            "logout" => {
                if resolved.args.is_empty() {
                    self.open_provider_auth(AuthSelectorKind::Logout, view)
                        .await?;
                    self.track_feature_outcome("logout", "initiated", None);
                } else {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /logout", view);
                }
            }
            "import" => {
                let command_text = if resolved.args.is_empty() {
                    "/import".to_string()
                } else {
                    format!("/import {}", resolved.args)
                };
                self.open_import_confirm(&command_text, view);
            }
            "traces" => {
                self.handle_traces_command(resolved, view);
            }
            // `/nightly [on|off|status]` (TS `interactive-mode.ts`
            // 5455-5484): status resolves the effective channel; on (or
            // bare) and off/stable save the `updateChannel` setting that
            // `/update` and `prime-agent update` follow.
            "nightly" => {
                let arg = resolved.args.trim().to_lowercase();
                if arg == "status" {
                    // The channel resolves through the client-settings seam; a surface
                    // without it never claims a channel.
                    let Some(settings) = &self.client_settings else {
                        self.note("/nightly is not available in this client yet", view);
                        return Ok(());
                    };
                    let preferred = settings.update_channel();
                    let channel = settings.effective_update_channel(&view.chrome.version);
                    let source = if preferred.is_some() {
                        "set in settings"
                    } else {
                        "inferred from the running version"
                    };
                    self.note(
                        &format!(
                            "Updates follow the {channel} channel ({source}). v{} installed.",
                            view.chrome.version
                        ),
                        view,
                    );
                    return Ok(());
                }
                if arg == "off" || arg == "stable" {
                    // The pin persists through the client-settings seam; a surface without
                    // it never claims the pin.
                    let Some(settings) = &self.client_settings else {
                        self.note("/nightly is not available in this client yet", view);
                        return Ok(());
                    };
                    if let Err(error) = settings.set_update_channel("stable") {
                        self.error_row(&format!("{error:#}"), view);
                        return Ok(());
                    }
                    self.note(
                        "Updates now follow the stable channel. Run /update to install the latest build.",
                        view,
                    );
                    return Ok(());
                }
                if !arg.is_empty() && arg != "on" {
                    self.error_row("Usage: /nightly [on|off|status]", view);
                    return Ok(());
                }
                let Some(settings) = &self.client_settings else {
                    self.note("/nightly is not available in this client yet", view);
                    return Ok(());
                };
                if let Err(error) = settings.set_update_channel("nightly") {
                    self.error_row(&format!("{error:#}"), view);
                    return Ok(());
                }
                self.note(
                    "Updates now follow the nightly channel. Run /update to install the latest nightly build.",
                    view,
                );
            }
            // `/factory [on|off|status]`: the factory's opt-in gate (the
            // operator's directive: the factory is disabled until the
            // user turns it on). The toggle persists `factory.enabled` —
            // the shared settings key the daemon's `factory_activity`
            // advertisement and the kernel's factory gate read — so the
            // factory surfaces on the next client start (the running
            // connection keeps the advertisement its hello was built
            // with).
            "bots" if resolved.args.trim().is_empty() => self.open_bots_page(view),
            "bots" => {
                let Some(settings) = &self.client_settings else {
                    self.note("/bots is not available in this client yet", view);
                    return Ok(());
                };
                let arg = resolved.args.trim().to_lowercase();
                match arg.as_str() {
                    "on" | "off" => {
                        let enabled = arg == "on";
                        if let Err(error) = settings.set_bots_enabled(enabled) {
                            self.error_row(&format!("{error:#}"), view);
                            return Ok(());
                        }
                        self.bots_enabled = enabled;
                        if enabled {
                            self.spawn_bots_dock_refresh();
                        }
                        self.update_subagent_summary(view);
                        let note = if enabled {
                            "Bots are enabled: new sandbox spawns are admitted. Existing bots keep their lifecycle (collect, delete) either way."
                        } else {
                            "Bots are disabled: new sandbox spawns are refused. Existing bots keep their lifecycle (collect, delete) either way."
                        };
                        self.note(note, view);
                    }
                    "status" => {
                        let note = if settings.bots_enabled() {
                            "Bots are enabled. New sandbox spawns are admitted; run /bots off to refuse them."
                        } else {
                            "Bots are disabled (off by default). Run /bots on to admit new sandbox spawns."
                        };
                        self.note(note, view);
                    }
                    _ => {
                        view.editor
                            .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                        self.error_row("Usage: /bots [on|off|status]", view);
                    }
                }
            }
            "factory" => {
                let arg = resolved.args.trim().to_lowercase();
                match arg.as_str() {
                    "on" => {
                        let Some(settings) = &self.client_settings else {
                            self.note("/factory is not available in this client yet", view);
                            return Ok(());
                        };
                        if let Err(error) = settings.set_factory_enabled(true) {
                            self.error_row(&format!("{error:#}"), view);
                            return Ok(());
                        }
                        self.note(
                            "The factory is enabled. Restart the client to surface the machines group (the machines page and the agent-side factory API follow the same gate).",
                            view,
                        );
                    }
                    "off" => {
                        // The lifecycle guard (the review round's finding):
                        // the kernel's control loop is not gated by the
                        // setting, so `off` while runs are live would keep
                        // admitting and collecting children while every
                        // factory surface — the namespace, the activity
                        // lane, and the page after the next client start —
                        // refuses: a running factory loses its stop and
                        // visibility path until the gate is enabled again.
                        // The write refuses while the session's kernel
                        // reports live runs, naming the count the dock
                        // shows; the runs stop first (the page's stop
                        // action or `rlm.factory.stop`). An unreadable
                        // count fails closed on the lane-advertised client
                        // (the only state where the guard matters): the
                        // count's own failure classes — a timed-out or
                        // malformed lane reply — cannot prove zero live
                        // runs, and an unknown liveness must not open the
                        // gate; the client retries once the lane answers.
                        // The kernel-not-running refusal never reaches the
                        // unreadable arm: the lane never builds a kernel
                        // and the kernel owns its run registry in memory,
                        // so that class reads as a definitive zero
                        // (`live_factory_runs`), not an unknown liveness —
                        // the off proceeds for a session with no kernel.
                        // A client whose hello never advertised the lane
                        // keeps the fail-open read: an older daemon has no
                        // executor to protect, and a client started before
                        // `/factory on` already sees the frozen hello the
                        // settled surfaces rule describes.
                        let lane_advertised = self.factory_activity_supported();
                        match self.live_factory_runs().await {
                            Some(live) if live > 0 => {
                                let runs = if live == 1 { "run is" } else { "runs are" };
                                let them = if live == 1 { "it" } else { "them" };
                                self.error_row(
                                    &format!(
                                        "Cannot disable the factory while {live} {runs} still live — stop {them} first (the run page's stop action or rlm.factory.stop), then /factory off."
                                    ),
                                    view,
                                );
                                return Ok(());
                            }
                            None if lane_advertised => {
                                self.error_row(
                                    "Cannot disable the factory: the live-run count could not be read from the factory lane — try /factory off again once it answers.",
                                    view,
                                );
                                return Ok(());
                            }
                            Some(_) | None => {}
                        }
                        let Some(settings) = &self.client_settings else {
                            self.note("/factory is not available in this client yet", view);
                            return Ok(());
                        };
                        if let Err(error) = settings.set_factory_enabled(false) {
                            self.error_row(&format!("{error:#}"), view);
                            return Ok(());
                        }
                        self.note(
                            "The factory is disabled. The machines group and page disappear on the next client start.",
                            view,
                        );
                    }
                    // Bare `/factory` opens the machines page wherever the
                    // daemon advertises the lane; without it, the status.
                    "" if self.factory_activity_supported() => {
                        self.open_factory_page(view, /*user_initiated*/ true);
                    }
                    "" | "status" => {
                        let Some(settings) = &self.client_settings else {
                            self.note("/factory is not available in this client yet", view);
                            return Ok(());
                        };
                        if settings.factory_enabled() {
                            self.note(
                                "The factory is enabled. Run /factory off to disable it.",
                                view,
                            );
                        } else {
                            self.note(
                                "The factory is disabled (off by default). Run /factory on to enable it (takes effect on the next client start).",
                                view,
                            );
                        }
                    }
                    _ => self.error_row("Usage: /factory [on|off|status]", view),
                }
            }
            // `/telemetry [status|on|off]`: the report (on/off and why, the
            // endpoint, the installation id), or the persisted switch the
            // running telemetry clients re-read at their next send.
            "telemetry" => {
                let Some(settings) = &self.client_settings else {
                    self.note("/telemetry is not available in this client yet", view);
                    return Ok(());
                };
                let report = match resolved.args.trim().to_lowercase().as_str() {
                    "" | "status" => Ok(settings.telemetry_status()),
                    "on" => settings.set_telemetry_enabled(true),
                    "off" => settings.set_telemetry_enabled(false),
                    _ => {
                        self.error_row("Usage: /telemetry [status|on|off]", view);
                        return Ok(());
                    }
                };
                match report {
                    Ok(report) => self.note(&report, view),
                    Err(error) => self.error_row(&format!("{error:#}"), view),
                }
            }
            // `/update` (the TS->Rust migration path): the confirm, then
            // the download+install runs OUT-OF-BAND (a background task —
            // the TUI stays mounted, the daemon keeps running, and the
            // update replaces only the on-disk binary, so the new build
            // takes effect on restart and nothing here blocks or tears
            // down; there is no busy guard to keep). The confirm carries
            // the preserve invariant: sessions and configuration
            // (~/.prime/agent) are never touched.
            "update" => {
                if !resolved.args.trim().is_empty() {
                    view.editor.set_text(text);
                    self.error_row("Usage: /update", view);
                    return Ok(());
                }
                if self.update_in_flight {
                    self.note_as(
                        "An update is already running; its outcome lands here when it finishes.",
                        StatusKind::Warning,
                        view,
                    );
                    return Ok(());
                }
                view.editor.set_text("");
                // The message is hand-wrapped to fit the panel rows (the
                // confirm renders each line truncated, never wrapped).
                view.overlay = Some(Overlay::Confirm {
                    panel: crate::confirm::ConfirmPanel::yes_no(
                        "Update Prime Agent",
                        "Update installs the latest Prime Agent build;\nyour sessions and configuration (~/.prime/agent) are never touched.\n\nThe update runs in the background — restart prime-agent after it\nfinishes to run the new build.",
                    ),
                    pending: PendingConfirm::Update,
                });
                self.dirty = true;
            }
            // The auth flows run in the client process; other management subcommands
            // surface through the `mcp` CLI command instead of the TUI.
            "mcp" => self.handle_mcp_command(resolved, view).await?,
            "secrets" => self.handle_secrets_command(resolved, view).await?,
            // `/plugins [search]` opens the `/mcp` view (this client folds the
            // catalog into it); an argument prefills its search field.
            "plugins" => {
                self.open_mcp_view("/plugins", view, "").await?;
                let search = resolved.args.trim();
                if !search.is_empty() {
                    if let Some(Overlay::Mcp(mcp)) = view.overlay.as_mut() {
                        mcp.paste(search);
                    }
                }
            }
            // An explicit `.jsonl` path exports the current branch; anything else
            // exports HTML.
            "export" => {
                self.handle_export_command(resolved);
            }
            // The session exports to a temp file and uploads as a secret gist.
            "share" => {
                if resolved.args.is_empty() {
                    self.handle_share_command();
                } else {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /share", view);
                }
            }
            // `/hotkeys`: the full keyboard-shortcut reference renders from the EFFECTIVE bindings
            // so user `keybindings.json` overrides show their keys (client-side rows only).
            "hotkeys" => {
                if !resolved.args.is_empty() {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /hotkeys", view);
                    return Ok(());
                }
                // The operator's 2026-09-26 directive: the guide renders as the read-only
                // info panel instead of the transcript flood.
                self.open_info_panel(
                    view,
                    Some("Hotkeys".to_string()),
                    InfoContent::Markdown(crate::hotkeys::hotkeys_guide(view.editor.keybindings())),
                );
                self.track_menu_opened("hotkeys", "command");
            }

            "session" => {
                if !resolved.args.is_empty() {
                    view.editor.set_text(text);
                    self.error_row("Usage: /session", view);
                    return Ok(());
                }
                let client = self.client.clone();
                let request = DaemonCommand::GetSessionStats {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                };
                self.run_off_loop("Loading session info…", async move {
                    let stats = super::ui_request(&client, request).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| match stats {
                        Ok(stats) => {
                            let name = ui.session_name.clone();
                            ui.open_info_panel(
                                view,
                                None,
                                InfoContent::Rows(info_commands::session_info_rows(
                                    &stats,
                                    name.as_deref(),
                                )),
                            );
                            ui.track_menu_opened("session", "command");
                        }
                        Err(error) => ui.error_row(&format!("{error:#}"), view),
                    }
                });
            }
            // `/context` (and its `/usage` alias): the agent tree with token/cost columns and
            // context utilization. The optional `all` argument is a deliberate TS delta (TS takes
            // none): past the row budget the default view collapses to the highest-usage agents;
            // `all` renders the whole tree.
            "context" => {
                let scope = match resolved.args.as_str() {
                    "" => info_commands::ContextTreeScope::Collapsed,
                    "all" => info_commands::ContextTreeScope::EveryAgent,
                    _ => {
                        view.editor.set_text(text);
                        self.error_row("Usage: /context [all]", view);
                        return Ok(());
                    }
                };
                let client = self.client.clone();
                let request = DaemonCommand::GetContextTree {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                };
                self.run_off_loop("Loading the context tree…", async move {
                    let tree = super::ui_request(&client, request).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| match tree {
                        Ok(tree) => {
                            // TS render width: clamp(columns - 2, 60, 120).
                            let width = terminal_columns().saturating_sub(2).clamp(60, 120);
                            let factory_runs =
                                crate::factory_view::parse_factory_runs(&ui.factory_graph);
                            ui.open_info_panel(
                                view,
                                None,
                                InfoContent::Rows(info_commands::context_tree_rows(
                                    &tree,
                                    width,
                                    scope,
                                    &factory_runs,
                                )),
                            );
                            ui.track_menu_opened("context", "command");
                        }
                        Err(error) => ui.error_row(&format!("{error:#}"), view),
                    }
                });
            }
            // The exact assembled prompt is unbounded, so it renders in the
            // scrollable info panel instead of flooding the transcript.
            "system-prompt" => {
                if !resolved.args.is_empty() {
                    view.editor.set_text(text);
                    self.error_row("Usage: /system-prompt", view);
                    return Ok(());
                }
                let client = self.client.clone();
                let request = DaemonCommand::GetSystemPrompt {
                    id: None,
                    active_session_id: self.active_session_id.clone(),
                    rest: Map::default(),
                };
                self.run_off_loop("Loading the system prompt…", async move {
                    let prompt = super::ui_request(&client, request).await;
                    move |ui: &mut SessionUi, view: &mut AgentView| match prompt {
                        Ok(data) => {
                            let prompt = data
                                .get("systemPrompt")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let mut rows = info_commands::system_prompt_header_rows(prompt);
                            rows.push(Vec::new());
                            rows.extend(info_commands::system_prompt_body_rows(prompt));
                            ui.open_info_panel(view, None, InfoContent::Rows(rows));
                            ui.track_menu_opened("system-prompt", "command");
                        }
                        Err(error) => ui.error_row(&format!("{error:#}"), view),
                    }
                });
            }
            // A client-side read of the logs directory (the daemon writes it, this
            // client lists it).
            "logs" => {
                if !resolved.args.is_empty() {
                    view.editor.set_text(text);
                    self.error_row("Usage: /logs", view);
                    return Ok(());
                }
                let Some(agent_dir) = pa_types::platform::agent_dir() else {
                    self.error_row(
                        "home directory not found: set HOME (or USERPROFILE on Windows)",
                        view,
                    );
                    return Ok(());
                };
                self.open_info_panel(
                    view,
                    None,
                    InfoContent::Rows(info_commands::logs_rows(&agent_dir.join("logs"))),
                );
                self.track_menu_opened("logs", "command");
            }
            // The shipped CHANGELOG.md entries, newest first; the TS accent `What's
            // New` title is the panel's title.
            "changelog" => {
                if !resolved.args.is_empty() {
                    view.editor.set_text(text);
                    self.error_row("Usage: /changelog", view);
                    return Ok(());
                }
                self.open_info_panel(
                    view,
                    Some("What's New".to_string()),
                    InfoContent::Markdown(info_commands::changelog_markdown(
                        &Self::changelog_path(),
                    )),
                );
                self.track_menu_opened("changelog", "command");
            }
            "settings" => {
                if !resolved.args.is_empty() {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /settings", view);
                    return Ok(());
                }
                self.open_settings_menu(view).await;
            }
            // Start a side question without touching the transcript; the pane stays
            // open for follow-ups until esc returns to the main thread.
            "btw" => {
                if resolved.args.is_empty() {
                    self.note_as("Usage: /btw <question>", StatusKind::Warning, view);
                    return Ok(());
                }
                self.start_side_question(&resolved.args, view);
            }
            "name" => {
                let name = resolved.args.trim();
                if name.is_empty() {
                    match &self.session_name {
                        Some(current) => self.note(&format!("Session name: {current}"), view),
                        None => self.note_as("Usage: /name <name>", StatusKind::Warning, view),
                    }
                    return Ok(());
                }
                self.spawn_set_session_name(name);
            }
            "fast" => {
                if !resolved.args.is_empty() {
                    self.error_row("Usage: /fast", view);
                    return Ok(());
                }
                self.handle_fast_command(view);
            }
            "tier" => {
                self.handle_tier_command(view, &resolved.args);
            }
            "rlm-max-depth" => {
                self.handle_rlm_max_depth_command(view, &resolved.args);
            }
            "speed" => {
                let arg = resolved.args.trim().to_lowercase();
                if !arg.is_empty() && arg != "on" && arg != "off" {
                    self.error_row("Usage: /speed [on|off]", view);
                    return Ok(());
                }
                let enable = match arg.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => !self.speed_display_enabled,
                };
                self.set_speed_display(enable, view);
            }
            "reload" => {
                if !resolved.args.is_empty() {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /reload", view);
                    return Ok(());
                }
                if self.run_busy() || self.work_in_flight() {
                    self.note_as(
                        "Wait for the current response to finish before reloading.",
                        StatusKind::Warning,
                        view,
                    );
                    return Ok(());
                }
                if view.compaction.is_some() {
                    self.note_as(
                        "Wait for compaction to finish before reloading.",
                        StatusKind::Warning,
                        view,
                    );
                    return Ok(());
                }
                self.handle_reload_command(view)?;
            }
            "heartbeat" => self.handle_heartbeat_command(&resolved.args, view),
            "heartbeats" => {
                if !resolved.args.is_empty() {
                    view.editor
                        .set_text(&format!("/{} {}", resolved.original_name, resolved.args));
                    self.error_row("Usage: /heartbeats", view);
                    return Ok(());
                }
                self.open_heartbeats_view(view);
            }
            other => {
                self.note(
                    &format!("/{other} is not available in this client yet"),
                    view,
                );
            }
        }
        Ok(())
    }

    /// The `SetSessionName` request for the active session: the one wire
    /// shape the `/name` and `/new --name` arms share.
    fn set_session_name_command(&self, name: &str) -> DaemonCommand {
        DaemonCommand::SetSessionName {
            id: None,
            active_session_id: self.active_session_id.clone(),
            name: name.to_string(),
            worker_token: None,
            rest: Map::default(),
        }
    }

    /// `/name`: the rename runs off the UI loop; its reply folds back
    /// through [`Self::apply_session_name_note`].
    fn spawn_set_session_name(&mut self, name: &str) {
        self.session_name_epoch += 1;
        let epoch = self.session_name_epoch;
        let client = self.client.clone();
        let request = self.set_session_name_command(name);
        let notes = self.session_name_notes.clone();
        let active_session_id = self.active_session_id.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            let outcome = client
                .request_ok(request)
                .await
                .map(drop)
                .map_err(|error| format!("{error:#}"));
            let _ = notes.send(SessionNameNote {
                active_session_id,
                epoch,
                name,
                outcome,
            });
        });
    }

    /// Fold a landed `/name` reply; a reply for a session this view no
    /// longer shows, or one a newer `/name` superseded, drops.
    pub(crate) fn apply_session_name_note(&mut self, note: SessionNameNote, view: &mut AgentView) {
        if note.active_session_id != self.active_session_id || note.epoch != self.session_name_epoch
        {
            return;
        }
        self.apply_session_name_outcome(&note.name, note.outcome, view);
    }

    /// On success the local name, the chrome's chat title, and the
    /// `Session name set:` row update; on failure the error row reports.
    fn apply_session_name_outcome(
        &mut self,
        name: &str,
        outcome: Result<(), String>,
        view: &mut AgentView,
    ) {
        match outcome {
            Ok(()) => {
                self.session_name = Some(name.to_string());
                view.chrome.chat_name = self.session_display();
                self.plain_row(&format!("Session name set: {name}"), view);
            }
            Err(error) => self.error_row(&error, view),
        }
    }

    /// Report a menu surface opening (`tui menu opened`), fire-and-forget;
    /// `menu` names the surface, `source` how it opened.
    pub(super) fn track_menu_opened(&self, menu: &'static str, source: &'static str) {
        if let Some(telemetry) = self.telemetry.clone() {
            tokio::spawn(async move {
                telemetry.menu_opened(menu, source).await;
            });
        }
    }

    /// Fetch the session's slash-command catalog in the background: the response carries the
    /// `skill:` commands; a fetch races a rebind silently — the epoch drops the stale response.
    pub(crate) fn spawn_command_catalog_refresh(&mut self) {
        self.command_refresh_epoch += 1;
        let epoch = self.command_refresh_epoch;
        // The clear rides the same FIFO channel ahead of the fetch's response, so the old rows drop
        // immediately — a rebind never offers stale cross-session commands.
        let _ = self.command_updates.send(CommandCatalogUpdate {
            epoch,
            skill_commands: Vec::new(),
        });
        let updates = self.command_updates.clone();
        let client = self.client.clone();
        let active_session_id = self.active_session_id.clone();
        tokio::spawn(async move {
            let request = DaemonCommand::GetCommands {
                id: None,
                active_session_id,
                rest: Map::default(),
            };
            let fetched = tokio::time::timeout(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                client.request_ok(request),
            )
            .await;
            let skill_commands = match fetched {
                Ok(Ok(data)) => crate::autocomplete::skill_command_entries(&data),
                // The catalog clears on failure.
                Ok(Err(_)) | Err(_) => Vec::new(),
            };
            let _ = updates.send(CommandCatalogUpdate {
                epoch,
                skill_commands,
            });
        });
    }

    /// Fold a landed command-catalog refresh into the session: the `skill:` commands replace the
    /// provider's list, gated by the `enableSkillCommands` setting; a stale epoch never applies.
    pub(crate) fn apply_command_catalog(
        &mut self,
        update: CommandCatalogUpdate,
        view: &mut AgentView,
    ) {
        if update.epoch < self.command_refresh_epoch {
            return;
        }
        // The cache keeps the raw fetch (the toggle re-applies it under the
        // setting's new value); the default applies when no settings seam exists.
        self.skill_commands_cache = update.skill_commands;
        let skills = if self
            .client_settings
            .as_ref()
            .is_none_or(|settings| settings.enable_skill_commands())
        {
            self.skill_commands_cache.clone()
        } else {
            Vec::new()
        };
        view.editor.set_autocomplete_skill_commands(skills);
        self.dirty = true;
    }

    /// The session's connection state (`get_connection_state` carries the connection fields;
    /// `get_state` serves the roster summary instead). `None` surfaces the failure as a note.
    pub(super) async fn connection_state(&mut self, view: &mut AgentView) -> Option<Value> {
        let reply = self
            .bounded_request(
                Duration::from_millis(UI_REQUEST_TIMEOUT_MS),
                self.connection_state_command(),
            )
            .await;
        self.apply_connection_state(reply, view)
    }

    /// The connection-state request, for off-loop reads that fold through
    /// [`Self::apply_connection_state`].
    pub(super) fn connection_state_command(&self) -> DaemonCommand {
        DaemonCommand::GetConnectionState {
            id: None,
            active_session_id: self.active_session_id.clone(),
            rest: Map::default(),
        }
    }

    /// Fold a connection-state read: `None` surfaces the failure as a note.
    pub(super) fn apply_connection_state(
        &mut self,
        reply: Result<Value>,
        view: &mut AgentView,
    ) -> Option<Value> {
        match reply {
            Ok(data) => {
                // The queue delivery mode rides the state and is cached here (every state
                // read is the single refresh seam).
                if let Some(mode) = data.get("steeringMode").and_then(Value::as_str) {
                    self.steering_mode = mode.to_string();
                }
                Some(data)
            }
            Err(error) => {
                self.note(&format!("{error:#}"), view);
                None
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::chat::ChatEntry;
    use tokio::sync::mpsc;

    #[tokio::test(flavor = "multi_thread")]
    async fn name_renames_off_the_ui_loop_and_drops_stale_replies() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("name.sock");
            let (release, held) = std::sync::mpsc::channel::<()>();
            let (mut session, server) = super::super::lifecycle::mock_session_with_handler(
                &socket,
                mpsc::unbounded_channel().0,
                &[],
                move |kind, _| {
                    if kind == "set_session_name" {
                        held.recv().unwrap();
                    }
                    None
                },
            )
            .await;
            let (notes_tx, mut notes_rx) = mpsc::unbounded_channel();
            session.session_name_notes = notes_tx;
            let mut view = AgentView::new(crate::theme::Theme::builtin(
                "prime",
                crate::theme::ColorMode::TrueColor,
            ));

            // The daemon holds its reply; the slash dispatch returns anyway.
            session
                .handle_slash("/name renamed", SubmitBehavior::Steer, &mut view)
                .await
                .unwrap();
            assert_eq!(session.session_name, None);

            release.send(()).unwrap();
            let note = notes_rx.recv().await.unwrap();
            session.apply_session_name_note(note, &mut view);
            assert_eq!(session.session_name.as_deref(), Some("renamed"));
            assert!(view.chat.iter().any(|row| matches!(
                row,
                ChatEntry::Status { text, .. } if text == "Session name set: renamed"
            )));

            let epoch = session.session_name_epoch;
            for (active_session_id, epoch) in [("another-session", epoch), ("s1", epoch - 1)] {
                session.apply_session_name_note(
                    SessionNameNote {
                        active_session_id: active_session_id.to_string(),
                        epoch,
                        name: "stale".to_string(),
                        outcome: Ok(()),
                    },
                    &mut view,
                );
            }
            assert_eq!(session.session_name.as_deref(), Some("renamed"));

            drop(session);
            server.abort();
        })
        .await
        .expect("the /name round trip completes within ten seconds");
    }
}
