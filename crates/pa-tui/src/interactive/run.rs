use super::{
    apply_startup_chrome, check_tmux_keyboard_setup, mpsc, run_onboarding_phase,
    spawn_session_reader, AgentView, Connection, ConnectionEffect, ConnectionEvent, DaemonClient,
    Duration, ExitGuard, HeadlessSettle, Instant, InteractiveOptions, InteractiveOutcome,
    PaneDrive, ReconnectConnect, Renderer, Result, SelectionOrigin, SessionPanel, SessionSelection,
    SessionUi, TerminalHandoff, UiInput, UiMode, VecDeque, ACTIVITY_POLL_INTERVAL,
    SESSION_RECONNECT_ATTEMPT_TIMEOUT_S, TELEMETRY_EXIT_TIMEOUT_MS,
};
use crate::suspend::SuspendTerminal;
use anyhow::Context;

const HEADLESS_SETTLE_TIMEOUT_MS: u64 = 60_000;

const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(16);
const SPINNER_INTERVAL_MS: u128 = 80;
const QUIET_TICK_INTERVAL: Duration = Duration::from_millis(50);

fn next_spinner_deadline(started: Instant, now: Instant) -> Instant {
    let into_phase = now.duration_since(started).as_millis() % SPINNER_INTERVAL_MS;
    now + Duration::from_millis((SPINNER_INTERVAL_MS - into_phase) as u64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionOpenRoute {
    Cli,
    AgentsView { panel: Option<SessionPanel> },
    Origin(SelectionOrigin),
}

/// # Errors
///
/// Returns `Err` when the interactive surface fails; the restore runs first whenever this run owned
/// or adopted the terminal.
pub async fn run_interactive(
    options: InteractiveOptions,
    ui: UiMode,
) -> Result<InteractiveOutcome> {
    run_interactive_route(options, ui, SessionOpenRoute::Cli).await
}

/// # Errors
///
/// Returns `Err` when the interactive surface fails or the open waits out the update-restart
/// window; the restore runs first whenever this run owned or adopted the terminal.
pub async fn run_interactive_agents_view_open(
    options: InteractiveOptions,
    ui: UiMode,
    panel: Option<SessionPanel>,
) -> Result<InteractiveOutcome> {
    run_interactive_route(options, ui, SessionOpenRoute::AgentsView { panel }).await
}

/// # Errors
///
/// Returns `Err` when the interactive surface fails or the open waits out the update-restart
/// window; the restore runs first whenever this run owned or adopted the terminal.
pub async fn run_interactive_origin_open(
    options: InteractiveOptions,
    ui: UiMode,
    origin: SelectionOrigin,
) -> Result<InteractiveOutcome> {
    run_interactive_route(options, ui, SessionOpenRoute::Origin(origin)).await
}

async fn run_interactive_route(
    options: InteractiveOptions,
    ui: UiMode,
    route: SessionOpenRoute,
) -> Result<InteractiveOutcome> {
    let owns_terminal = matches!(ui, UiMode::Terminal);
    let surface_mounted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mounted = std::sync::Arc::clone(&surface_mounted);
    match run_interactive_surface(options, ui, route, mounted).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            if owns_terminal
                && (surface_mounted.load(std::sync::atomic::Ordering::SeqCst)
                    || crate::altscreen::active())
            {
                crate::exit_restore::restore_terminal();
            }
            Err(error)
        }
    }
}

async fn settled_sequence(
    client: &DaemonClient,
    active_session_id: String,
    message: String,
    timeout_ms: u64,
) -> anyhow::Result<u64> {
    let input = pa_types::daemon::PromptInput {
        content: None,
        images: None,
        streaming_behavior: Some(pa_types::daemon::StreamingBehavior::Steer),
        queue_if_busy: Some(true),
        expand_prompt_templates: None,
        source: None,
        agent_message_id: None,
        custom_message: None,
        queue_key: None,
        prefix_messages: None,
        admission_id: None,
        rlm_notice_nonce: None,
    };
    let waited = client
        .request_with_timeout(
            pa_types::daemon::DaemonCommand::PromptAndWait {
                id: None,
                active_session_id: active_session_id.clone(),
                message,
                input,
                rest: serde_json::Map::default(),
            },
            timeout_ms,
        )
        .await?;
    anyhow::ensure!(waited.success, "prompt_and_wait failed: {:?}", waited.error);
    let children = client
        .request_with_timeout(
            pa_types::daemon::DaemonCommand::GetRlmChildren {
                id: None,
                active_session_id,
                rest: serde_json::Map::default(),
            },
            timeout_ms,
        )
        .await?;
    children
        .data
        .as_ref()
        .and_then(|data| data.get("eventSequence"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("get_rlm_children carried no eventSequence"))
}

async fn run_interactive_surface(
    options: InteractiveOptions,
    ui: UiMode,
    route: SessionOpenRoute,
    surface_mounted: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<InteractiveOutcome> {
    // The TS theme emits raw ANSI color codes regardless of NO_COLOR; match that.
    crossterm::style::force_color_output(true);
    // The first open attempt uses this connection (a fresh-pane connect failure must stay a
    // pre-mount failure); a wait retry reconnects against the successor daemon.
    let (client, events) = DaemonClient::connect_with_retry(&options.socket_path)
        .await
        .with_context(|| "the interactive UI could not attach to the daemon")?;
    let (notes_tx, mut notes_rx) = mpsc::unbounded_channel::<String>();
    let (compaction_abort_tx, mut compaction_abort_rx) =
        mpsc::unbounded_channel::<crate::session_ui::CompactionAbortNote>();
    let (prompt_tx, mut prompt_rx) =
        mpsc::unbounded_channel::<crate::session_ui::PromptSubmitNote>();
    let (share_tx, mut share_rx) = mpsc::unbounded_channel::<crate::session_ui::ShareNote>();
    let (update_tx, mut update_rx) = mpsc::unbounded_channel::<crate::session_ui::UpdateNote>();
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel::<crate::session_ui::ReloadNote>();
    let (traces_upload_tx, mut traces_upload_rx) =
        mpsc::unbounded_channel::<crate::session_ui::TracesUploadNote>();
    let (catalog_tx, mut catalog_rx) =
        mpsc::unbounded_channel::<crate::session_ui::ModelCatalogUpdate>();
    let (heartbeats_tx, mut heartbeats_rx) =
        mpsc::unbounded_channel::<crate::session_ui::HeartbeatsUpdate>();
    let (auth_panel_tx, mut auth_panel_rx) =
        mpsc::unbounded_channel::<crate::auth_panel::AuthPanelRequest>();
    let (bash_tx, mut bash_rx) = mpsc::unbounded_channel::<crate::session_ui::BashActivityUpdate>();
    // Background factory refreshes (the factory page's watch+graph
    // cadence and the dock count's poll) report here; the loop folds them
    // into the session — the open page's panels and the dock's count.
    let (factory_tx, mut factory_rx) =
        mpsc::unbounded_channel::<crate::session_ui::FactoryUpdate>();
    // The machine-library page's open-path list fetch reports here; the
    // loop folds the reply into the open page.
    let (library_tx, mut library_rx) =
        mpsc::unbounded_channel::<crate::session_ui::LibraryUpdate>();
    // Background slash-command-catalog refreshes (`get_commands`) report
    // here; the loop folds the session's skill commands into the
    // autocomplete provider.
    let (commands_tx, mut commands_rx) =
        mpsc::unbounded_channel::<crate::session_ui::CommandCatalogUpdate>();
    let (page_tx, mut page_rx) = mpsc::unbounded_channel::<crate::session_ui::TranscriptPageNote>();
    // The double-Ctrl+C force-quit guard: the terminal reader observes the pair while this loop is
    // wedged in a daemon request; a std-thread watchdog enforces the exit deadline without the
    // runtime.
    let exit_guard = ExitGuard::new();

    // The view and the terminal surface come up BEFORE the session attach: the pane paints the
    // startup chrome immediately, and the transcript renders when the snapshot lands.
    let theme_name = resolve_startup_theme_name(&options.theme, options.client_settings.as_deref());
    // The startup theme never awaits a package resolve before the first paint
    // (AGENTS.md): built-in names load without any context, and a custom name
    // paints with `prime` while the resolve runs in the background — the loaded
    // theme (or its fallback warning) folds into the open view when it lands.
    let (loaded_theme, mut theme_resolution) =
        startup_theme(&theme_name, options.client_settings.clone());
    let theme_warning = loaded_theme.warning;
    let mut view = AgentView::new(loaded_theme.theme);
    view.code_block_indent = options.code_block_indent.clone();
    // The file-completion provider browses the SESSION cwd, not the process cwd: the completion
    // menu must browse the directory the user sees.
    let provider =
        crate::autocomplete::CombinedAutocompleteProvider::from_registry(options.cwd.clone());
    provider.start_file_index();
    view.editor.set_autocomplete_provider(Box::new(provider));
    view.editor.set_keybindings(options.keybindings.clone());
    view.show_images = options.show_images;
    view.editor.set_emoji_shortcodes(
        options
            .client_settings
            .as_ref()
            .is_none_or(|settings| settings.emoji_shortcodes()),
    );
    if let Some(settings) = &options.client_settings {
        view.show_hardware_cursor = settings.show_hardware_cursor();
        view.detail = crate::chat::Detail::from_wire_name(&settings.chat_detail());
    }
    apply_startup_chrome(&mut view, &options);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiInput>();
    let headless = matches!(ui, UiMode::Headless(_));
    let _surface_restore = crate::exit_restore::SurfaceRestore::armed();
    let mut renderer = Renderer::setup(
        ui,
        ui_tx,
        exit_guard.clone(),
        options.fullscreen_mouse,
        &surface_mounted,
    )?;
    let opening_paints = !headless
        && matches!(
            &options.session,
            SessionSelection::New | SessionSelection::NewChild { .. }
        );
    if opening_paints {
        if let Some(renderer) = renderer.is_terminal_mut() {
            crate::app::draw(renderer, &mut view)?;
        }
    }
    let mut first_connection = Some((client, events));
    let mut open_task = {
        let options = options.clone();
        let notes_tx = notes_tx.clone();
        let compaction_abort_tx = compaction_abort_tx.clone();
        let prompt_tx = prompt_tx.clone();
        let share_tx = share_tx.clone();
        let reload_tx = reload_tx.clone();
        let traces_upload_tx = traces_upload_tx.clone();
        let update_tx = update_tx.clone();
        let catalog_tx = catalog_tx.clone();
        let auth_panel_tx = auth_panel_tx.clone();
        let heartbeats_tx = heartbeats_tx.clone();
        let bash_tx = bash_tx.clone();
        let factory_tx = factory_tx.clone();
        let library_tx = library_tx.clone();
        let commands_tx = commands_tx.clone();
        let page_tx = page_tx.clone();
        let waits_through_update_restart = !matches!(route, SessionOpenRoute::Cli);
        tokio::spawn(async move {
            crate::update_restart_wait::wait_through_update_restart(
                waits_through_update_restart,
                crate::update_restart_wait::DAEMON_UPDATE_RESTART_OPEN_WAIT_MS,
                crate::update_restart_wait::DAEMON_UPDATE_RESTART_OPEN_RETRY_MS,
                || {
                    let first = first_connection.take();
                    let options = options.clone();
                    let notes_tx = notes_tx.clone();
                    let compaction_abort_tx = compaction_abort_tx.clone();
                    let prompt_tx = prompt_tx.clone();
                    let share_tx = share_tx.clone();
                    let reload_tx = reload_tx.clone();
                    let traces_upload_tx = traces_upload_tx.clone();
                    let update_tx = update_tx.clone();
                    let catalog_tx = catalog_tx.clone();
                    let auth_panel_tx = auth_panel_tx.clone();
                    let heartbeats_tx = heartbeats_tx.clone();
                    let bash_tx = bash_tx.clone();
                    let factory_tx = factory_tx.clone();
                    let library_tx = library_tx.clone();
                    let commands_tx = commands_tx.clone();
                    let page_tx = page_tx.clone();
                    async move {
                        let (client, events) = match first {
                            Some(first) => first,
                            None => DaemonClient::connect(&options.socket_path)
                                .await
                                .with_context(|| {
                                    "the interactive UI could not attach to the daemon"
                                })?,
                        };
                        let session = SessionUi::open(
                            client,
                            &options,
                            notes_tx,
                            compaction_abort_tx,
                            prompt_tx,
                            share_tx,
                            reload_tx,
                            update_tx,
                            traces_upload_tx,
                            catalog_tx,
                            auth_panel_tx,
                            crate::session_ui::ActivityUpdates {
                                heartbeats: heartbeats_tx,
                                bash: bash_tx,
                                factory: factory_tx,
                                library: library_tx,
                                commands: commands_tx,
                            },
                            page_tx,
                        )
                        .await?;
                        Ok((events, session))
                    }
                },
            )
            .await
        })
    };
    let mut pending: VecDeque<UiInput> = VecDeque::new();
    let mut echoing = matches!(
        &options.session,
        SessionSelection::New | SessionSelection::NewChild { .. }
    );
    let mut ui_input_closed = false;
    let mut last_render_at: Option<Instant> = None;
    let mut render_deadline: Option<Instant> = None;
    let mut opening_dirty = false;
    let opening_serves_input = options.onboarding.is_none();
    let open_outcome = loop {
        tokio::select! {
            open_result = &mut open_task => {
                break match open_result {
                    Ok(outcome) => outcome,
                    Err(join_error) => Err(anyhow::anyhow!(
                        "the session open task failed: {join_error}"
                    )),
                };
            }
            maybe_input = async {
                if ui_input_closed {
                    std::future::pending::<Option<UiInput>>().await
                } else {
                    ui_rx.recv().await
                }
            }, if opening_serves_input => {
                match maybe_input {
                    None => {
                        ui_input_closed = true;
                    }
                    Some(input) => match input {
                        UiInput::Key(key) => {
                            if let Some(id) = crate::keys::key_event_to_id(&key) {
                                if view
                                    .editor
                                    .keybindings()
                                    .matches(&id, "app.exit")
                                    && view.editor.get_text().is_empty()
                                    && echoing
                                {
                                    exit_guard.arm_for_exit();
                                    renderer.finish(&mut view, false);
                                    return Ok(InteractiveOutcome {
                                        frames: Vec::new(),
                                        ..Default::default()
                                    });
                                }
                                let editor_motion = matches!(
                                    id.as_str(),
                                    "backspace" | "delete" | "left" | "right" | "space"
                                ) || id.chars().count() == 1;
                                if echoing
                                    && editor_motion
                                    && !crate::session_ui::opening_echo_key_claimed(
                                        view.editor.keybindings(),
                                        &id,
                                        &view.editor,
                                    )
                                {
                                    view.editor.handle_input(&id);
                                    opening_dirty = true;
                                } else {
                                    echoing = false;
                                    pending.push_back(UiInput::Key(key));
                                }
                            }
                        }
                        UiInput::Paste(text) => {
                            if echoing {
                                let _ = view.editor.handle_paste(&text);
                                opening_dirty = true;
                            } else {
                                pending.push_back(UiInput::Paste(text));
                            }
                        }
                        UiInput::Resize => {
                            if let Ok((_width, height)) = crossterm::terminal::size() {
                                view.set_terminal_rows(height);
                            }
                            opening_dirty = true;
                        }
                        UiInput::InputChunkEnd => {}
                        other => {
                            echoing = false;
                            pending.push_back(other);
                        }
                    },
                }
                if opening_paints && opening_dirty {
                    let now = Instant::now();
                    if last_render_at
                        .is_none_or(|at| now.duration_since(at) >= MIN_RENDER_INTERVAL)
                    {
                        if let Some(renderer) = renderer.is_terminal_mut() {
                            crate::app::draw(renderer, &mut view)?;
                        }
                        last_render_at = Some(now);
                        opening_dirty = false;
                        render_deadline = None;
                    } else {
                        render_deadline =
                            last_render_at.map(|at| at + MIN_RENDER_INTERVAL);
                    }
                }
            }
            () = async {
                match render_deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }, if render_deadline.is_some() => {
                render_deadline = None;
                if let Some(renderer) = renderer.is_terminal_mut() {
                    crate::app::draw(renderer, &mut view)?;
                }
                last_render_at = Some(Instant::now());
                opening_dirty = false;
            }
        }
    };
    let ((events, mut session), waited_for_update_restart) = match open_outcome {
        Ok(opened) => opened,
        Err(error) => {
            let unknown_session_refusal = |selector: &str| {
                let expected = format!("Unknown active session: {selector}");
                error.chain().any(|cause| {
                    cause
                        .downcast_ref::<crate::daemon_client::RequestRejected>()
                        .is_some_and(|rejection| rejection.message == expected)
                })
            };
            if let SessionSelection::Attach(selector) = &options.session {
                if unknown_session_refusal(selector) {
                    exit_guard.cancel();
                    let frames = renderer.finish(&mut view, true);
                    return Ok(InteractiveOutcome {
                        return_to_agents_view: true,
                        agents_view_notice: Some(format!(
                            "Session {selector} is no longer running — pick a session to continue."
                        )),
                        frames,
                        ..Default::default()
                    });
                }
            }
            if crate::daemon_client::is_daemon_timeout(&error) {
                exit_guard.cancel();
                let frames = renderer.finish(&mut view, true);
                return Ok(InteractiveOutcome {
                    return_to_agents_view: true,
                    agents_view_notice: Some(format!("{error:#} — pick a session to continue.")),
                    frames,
                    ..Default::default()
                });
            }
            // Any other daemon refusal gets the same session-picker fallback.
            if crate::daemon_client::is_daemon_rejection(&error) {
                exit_guard.cancel();
                let frames = renderer.finish(&mut view, true);
                return Ok(InteractiveOutcome {
                    return_to_agents_view: true,
                    agents_view_notice: Some(format!("{error:#}")),
                    frames,
                    ..Default::default()
                });
            }
            if crate::update_restart_wait::is_update_restart_deadline_error(&error) {
                exit_guard.cancel();
                let frames = renderer.finish(&mut view, true);
                return Ok(InteractiveOutcome {
                    return_to_agents_view: true,
                    agents_view_notice: Some(format!("{error:#}")),
                    frames,
                    ..Default::default()
                });
            }
            if renderer.is_terminal() {
                exit_guard.arm_for_exit();
            }
            renderer.finish(&mut view, false);
            return Err(error);
        }
    };
    session.exit_guard = exit_guard.clone();
    // The supervisor reader's death watch: the event channel stays open across a supervisor socket
    // loss, so this watch is the signal the reconnect driver arms on. Taken from the LIVE session
    // client after the open (a wait retry may have reconnected). One-shot: the arm consumes it (a
    // fired watch would hot-spin the select), and a reattach installs the fresh client's.
    let mut reader_dead = Some(session.client.reader_dead());
    if headless {
        session.osc_sink = crate::clipboard::OscSink::Buffer(Vec::new());
    }
    // The tray's context usage came in with the attach snapshot, so the
    // open path does not block on a stats fetch.
    session.spawn_model_catalog_refresh();
    session.rebuild_view(&mut view, &crate::session_ui::RebuildKind::Rebind);
    // The cross-view layout handoff's adopt (view::handoff): a re-entry whose attach cursor exactly
    // matches the previous run's held handoff holds its visible-window packs for the first draw;
    // any chat mutation retires it. A cursor-less re-attach never adopts.
    if session.attach_cursor_present {
        view.adopt_layout_handoff(
            &session.session_id,
            &session.attach_event_generation,
            session.attach_event_sequence,
        );
    }
    if let Some(notice) = theme_warning {
        view.push_entry(crate::chat::ChatEntry::Status {
            text: format!("\u{26a0} {notice}"),
            kind: crate::chat::StatusKind::Warning,
        });
        session.dirty = true;
    }
    if let Some(notice) = check_tmux_keyboard_setup().await {
        view.push_entry(crate::chat::ChatEntry::Status {
            text: format!("\u{26a0} {notice}"),
            kind: crate::chat::StatusKind::Warning,
        });
        session.dirty = true;
    }
    if waited_for_update_restart {
        let notice = crate::update_restart_wait::DAEMON_UPDATE_RESTART_WAIT_NOTICE;
        view.push_entry(crate::chat::ChatEntry::Status {
            text: format!("\u{26a0} {notice}"),
            kind: crate::chat::StatusKind::Warning,
        });
        session.dirty = true;
    }
    if let Some(provider) = session.current_model_provider().await {
        session
            .maybe_warn_anthropic_subscription_auth_if_subscribed(
                Some(provider.as_str()),
                &mut view,
            )
            .await;
    }
    session.maybe_show_telemetry_notice(&mut view);
    session.restore_prompt_stash_on_open(&mut view);
    match route {
        SessionOpenRoute::AgentsView { panel: Some(panel) } => {
            session.open_agents_view_panel(panel, true, &mut view);
        }
        SessionOpenRoute::Origin(origin) => {
            session.open_agents_view_panel(origin.panel, origin.closes_to_agents_view, &mut view);
        }
        SessionOpenRoute::AgentsView { panel: None } | SessionOpenRoute::Cli => {}
    }
    let mut headless_done = false;
    let mut headless_settle_deadline: Option<Instant> = None;
    let mut headless_settle_pending = false;
    if let Some(task) = options.onboarding.clone() {
        let mut drive = PaneDrive {
            ui_rx: &mut ui_rx,
            renderer: &mut renderer,
            exit_guard: &exit_guard,
            keybindings: view.editor.keybindings().clone(),
            auth_panel_rx: &mut auth_panel_rx,
            headless_done: &mut headless_done,
        };
        let exit_requested =
            run_onboarding_phase(&task, &mut session, &mut view, &mut drive).await?;
        if exit_requested {
            exit_guard.arm_for_exit();
            session.detach_for_exit().await;
            renderer.finish(&mut view, false);
            return Ok(InteractiveOutcome {
                active_session_id: session.active_session_id.clone(),
                session_id: session.session_id.clone(),
                resume_hint: None,
                last_assistant_text: None,
                frames: Vec::new(),
                clipboard_emissions: Vec::new(),
                agents_view_scope: None,
                return_to_agents_view: false,
                selection_request: None,
                selection_rlm_depth: None,
                selection_origin: None,
                copies: Vec::new(),
                opened_urls: Vec::new(),
                agents_view_notice: None,
                handoff_seeds: 0,
            });
        }
    }
    if let Some(initial) = &options.initial_message {
        session
            .submit_prompt(initial, crate::session_ui::SubmitBehavior::Steer, &mut view)
            .await?;
    }

    if !pending.is_empty() && session.dirty {
        if let Some(renderer) = renderer.is_terminal_mut() {
            crate::app::draw(renderer, &mut view)?;
        } else {
            renderer.render_headless(&mut session, &mut view);
        }
        session.dirty = false;
    }

    // `pending` rides in from the opening phase: typed-ahead inputs
    // queued behind the open dispatch first, in order.
    let mut last_bash_refresh = Instant::now();
    let mut last_factory_refresh = Instant::now();
    // The enhanced-key modes settle once (kitty answer or fallback) and
    // report one adoption event; headless runs hold pipes and never probe.
    let mut enhanced_keys_pending = renderer.is_terminal();
    // The hyperlink capability is env-based, settles at run start; terminal runs report it once.
    let mut hyperlinks_pending = renderer.is_terminal();
    // State changes coalesce into at most one frame per MIN_RENDER_INTERVAL_MS; `render_deadline`
    // is armed while a dirty frame waits out the interval.
    let mut last_render_at: Option<Instant> = None;
    let mut render_deadline: Option<Instant> = None;
    let mut quiet_tick_deadline: Option<Instant> = None;
    let mut anim_started: Option<Instant> = None;
    // The spinner phase painted by the last frame (`usize::MAX` before the first): a quiet turn
    // only dirties when the 80ms phase advances.
    let mut last_pulse_phase: usize = usize::MAX;
    // Whether the Ctrl+C exit hint painted a frame that the expiry must clear.
    let mut hint_painted = false;
    let mut running = true;
    let mut wait_idle_deadline: Option<Instant> = None;
    // The headless `SubmitAndSettle` barrier's target and deadline.
    let mut settle_target: Option<(u64, Instant)> = None;
    // The headless render barrier's armed state: its deadline, and the
    // frames captured at arming (the `WaitRender` condition scans only
    // frames rendered after the barrier became the queue's head, so a
    // needle that already scrolled out of an older frame still satisfies
    // it; `WaitGone` checks only the newest frame).
    let mut wait_render_deadline: Option<Instant> = None;
    let mut wait_render_baseline: usize = 0;
    // The in-flight reconnect attempt's connect leg (spawned off the loop, so the connect+hello
    // wait never blocks UI input or the render); the reattach leg runs inline on the loop.
    let mut reconnect_connect: Option<ReconnectConnect> = None;
    // The session's event stream; `None` once it closed, until a reattach installs the fresh one
    // (a closed receiver resolves instantly and forever, which would hot-spin the select).
    let mut events = Some(events);

    'run: while running {
        if !session.dirty {
            session.spawn_transcript_page(&mut view);
        }
        if enhanced_keys_pending {
            if let Some((kitty, modify_other_keys)) = crate::enhanced_keys::settle_state() {
                if let Some(telemetry) = &session.telemetry {
                    telemetry.enhanced_keys(kitty, modify_other_keys).await;
                }
                enhanced_keys_pending = false;
            }
        }

        if hyperlinks_pending {
            if let Some(telemetry) = session.telemetry.clone() {
                let enabled = crate::hyperlinks::hyperlinks_enabled();
                tokio::spawn(async move {
                    telemetry.hyperlinks_active(enabled).await;
                });
            }
            hyperlinks_pending = false;
        }

        let mut inputs_pending = !pending.is_empty();
        while inputs_pending {
            if let Some(UiInput::WaitIdle { timeout_ms }) = pending.front() {
                let timeout_ms = *timeout_ms;
                if session.turn_active
                    || !view.queued.is_empty()
                    || view.queued.starting.is_some()
                    || session.prompt_submits_in_flight() > 0
                {
                    if wait_idle_deadline.is_none() {
                        wait_idle_deadline =
                            Some(Instant::now() + Duration::from_millis(timeout_ms));
                    } else if Instant::now() > wait_idle_deadline.unwrap() {
                        wait_idle_deadline = None;
                        pending.pop_front();
                        session.note("timed out waiting for the turn to finish", &mut view);
                    }
                    inputs_pending = false;
                } else {
                    wait_idle_deadline = None;
                    pending.pop_front();
                }
            } else if let Some((text, timeout_ms)) = match pending.front() {
                Some(UiInput::SubmitAndSettle { text, timeout_ms }) => {
                    Some((text.clone(), *timeout_ms))
                }
                _ => None,
            } {
                let Some((settled, deadline)) = settle_target else {
                    match settled_sequence(
                        &session.client,
                        session.active_session_id.clone(),
                        text,
                        timeout_ms,
                    )
                    .await
                    {
                        Ok(settled) => {
                            settle_target =
                                Some((settled, Instant::now() + Duration::from_millis(timeout_ms)));
                        }
                        Err(error) => {
                            session.note(&format!("settle barrier failed: {error:#}"), &mut view);
                            pending.pop_front();
                        }
                    }
                    continue;
                };
                if session.last_event_sequence >= settled {
                    settle_target = None;
                    pending.pop_front();
                } else if Instant::now() > deadline {
                    session.note("timed out waiting for the turn to settle", &mut view);
                    settle_target = None;
                    pending.pop_front();
                } else {
                    inputs_pending = false;
                }
            } else if let Some((needle, timeout_ms, present)) = match pending.front() {
                Some(UiInput::WaitRender { needle, timeout_ms }) => {
                    Some((needle.clone(), *timeout_ms, true))
                }
                Some(UiInput::WaitGone { needle, timeout_ms }) => {
                    Some((needle.clone(), *timeout_ms, false))
                }
                _ => None,
            } {
                let current_state_ok = renderer.headless_frames().is_some_and(|frames| {
                    frames
                        .last()
                        .is_some_and(|frame| frame.contains(needle.as_str()) == present)
                });
                if wait_render_deadline.is_none() {
                    if current_state_ok {
                        pending.pop_front();
                    } else {
                        wait_render_baseline =
                            renderer.headless_frames().map_or(0, <[String]>::len);
                        wait_render_deadline =
                            Some(Instant::now() + Duration::from_millis(timeout_ms));
                        inputs_pending = false;
                    }
                } else {
                    let satisfied = renderer.headless_frames().is_some_and(|frames| {
                        if present {
                            frames
                                .get(wait_render_baseline..)
                                .unwrap_or_default()
                                .iter()
                                .any(|frame| frame.contains(needle.as_str()))
                        } else {
                            !frames
                                .last()
                                .is_some_and(|frame| frame.contains(needle.as_str()))
                        }
                    });
                    if satisfied {
                        wait_render_deadline = None;
                        pending.pop_front();
                    } else if Instant::now() > wait_render_deadline.unwrap() {
                        wait_render_deadline = None;
                        pending.pop_front();
                        session.note(
                            if present {
                                "timed out waiting for the headless render condition"
                            } else {
                                "timed out waiting for the headless render to clear"
                            },
                            &mut view,
                        );
                    } else {
                        inputs_pending = false;
                    }
                }
            } else if let Some(input) = pending.pop_front() {
                if let UiInput::Timestamp(sender) = input {
                    sender.send((Instant::now(), renderer.headless_renders()))?;
                    continue;
                }
                let chunk_end = matches!(input, UiInput::InputChunkEnd);
                if !chunk_end {
                    session.dirty = true;
                }
                match input {
                    UiInput::Key(key) => {
                        session.stop_selection_auto_scroll();
                        match session.handle_key(key, &mut view, &mut running).await {
                            Ok(()) => {}
                            Err(error)
                                if crate::daemon_client::is_daemon_rejection(&error)
                                    || crate::daemon_client::is_daemon_unreachable(&error) =>
                            {
                                session.error_row(&format!("{error:#}"), &mut view);
                            }
                            Err(error) => return Err(error),
                        }
                        if session.pending_traces_login() {
                            session.run_traces_login(&mut view);
                        }
                        if session.take_suspend_request() && renderer.is_terminal_mut().is_some() {
                            match crate::suspend::suspend_cycle(
                                &mut crate::suspend::ProcessSignals,
                                &mut TerminalHandoff {
                                    renderer: &mut renderer,
                                    view: &mut view,
                                },
                            ) {
                                Ok(()) => session.track_suspend_used("resumed"),
                                Err(error) => {
                                    session.track_suspend_used("failed");
                                    session.error_row(&format!("{error:#}"), &mut view);
                                    let _ = renderer.resume();
                                }
                            }
                        }
                        if let Some(command) = session.take_external_editor_request() {
                            let reader = match &renderer {
                                Renderer::Terminal {
                                    ui_tx, exit_guard, ..
                                } => Some((ui_tx.clone(), exit_guard.clone())),
                                Renderer::Headless { .. } => None,
                            };
                            if let Some((ui_tx, exit_guard)) = reader {
                                crate::input::stop_reader();
                                // The suspend path's SIGINT shield: the handoff restores cooked
                                // mode (ISIG), and a cooked-mode editor wrapper (`code --wait`,
                                // `subl -w`) turns Ctrl+C into SIGINT for the shared foreground
                                // group — the default disposition would kill the TUI mid-edit. The
                                // no-op handler (never SIG_IGN) keeps the child's own Ctrl+C
                                // (handled signals reset across exec).
                                let mut signals = crate::suspend::ProcessSignals;
                                let shielded = if crate::suspend::supported() {
                                    use crate::suspend::SuspendSignals;
                                    signals.ignore_sigint()
                                } else {
                                    Ok(())
                                };
                                let stopped = shielded.and_then(|()| {
                                    TerminalHandoff {
                                        renderer: &mut renderer,
                                        view: &mut view,
                                    }
                                    .stop()
                                });
                                let outcome = match stopped {
                                    Ok(()) => {
                                        crate::external_editor::edit(
                                            &command,
                                            &view.editor.get_expanded_text(),
                                        )
                                        .await
                                    }
                                    Err(error) => Err(error),
                                };
                                if crate::suspend::supported() {
                                    use crate::suspend::SuspendSignals;
                                    let _ = signals.restore_sigint();
                                }
                                let resumed = TerminalHandoff {
                                    renderer: &mut renderer,
                                    view: &mut view,
                                }
                                .resume();
                                if let Err(error) = resumed {
                                    session.error_row(&format!("{error:#}"), &mut view);
                                }
                                spawn_session_reader(ui_tx, exit_guard);
                                session.apply_external_editor_outcome(outcome, &mut view);
                            }
                        }
                        // The `/mcp` view resolved to an auth request: mount the inline auth panel
                        // and spawn the client auth command — no flow touches the terminal.
                        if session.pending_mcp_auth() {
                            session.run_mcp_auth(&mut view);
                        }
                    }
                    UiInput::Paste(text) => {
                        session.stop_selection_auto_scroll();
                        session.handle_paste(&text, &mut view);
                    }
                    // A mouse report reaches the transcript scroll dispatch's wheel branch;
                    // non-wheel reports are consumed inside.
                    UiInput::Mouse(event) => {
                        session.handle_mouse(event, &mut view);
                    }
                    // The headless plan's pause step or the end of a terminal write: the queued
                    // keystroke batch ahead of this barrier is fully handled, so the parked
                    // suggestions materialize now (into this input's inline paint on a terminal).
                    UiInput::SettleIdle | UiInput::InputChunkEnd => {
                        session.materialize_editor_autocomplete(&mut view);
                    }
                    UiInput::Submit(text) => {
                        session.stop_selection_auto_scroll();
                        let dispatched = session
                            .submit_prompt(
                                &text,
                                crate::session_ui::SubmitBehavior::Steer,
                                &mut view,
                            )
                            .await;
                        if let Err(error) = dispatched {
                            session.error_row(&format!("{error:#}"), &mut view);
                            view.editor.set_text(&text);
                            session.dirty = true;
                        }
                        if session.pending_traces_login() {
                            session.run_traces_login(&mut view);
                        }
                    }
                    UiInput::Timestamp(_) => unreachable!("timing marker handled above"),
                    UiInput::HeadlessDone => headless_done = true,
                    UiInput::WaitRender { .. } | UiInput::WaitGone { .. } => {
                        unreachable!("render barrier handled above")
                    }
                    UiInput::ScrollTop => {
                        session.stop_selection_auto_scroll();
                        view.scroll_to_top();
                        session.window.request_head();
                    }
                    UiInput::Resize => {
                        session.stop_selection_auto_scroll();
                        if let Ok((_width, height)) = crossterm::terminal::size() {
                            view.set_terminal_rows(height);
                        }
                    }
                    UiInput::WaitIdle { .. } | UiInput::SubmitAndSettle { .. } => {
                        unreachable!("barrier handled above")
                    }
                }
                if let Some(renderer) = renderer
                    .is_terminal_mut()
                    .filter(|_| !chunk_end || session.dirty)
                {
                    if !session.open_agents_view && session.pending_selection.is_none() {
                        view.chrome.tray_override = session.tray_override(&view);
                        crate::app::draw(renderer, &mut view)?;
                        last_render_at = Some(Instant::now());
                        last_pulse_phase = view.pulse_frame;
                        render_deadline = None;
                    }
                    session.dirty = false;
                }
                // An exit key must not wait out the select tick before the bounded shutdown path
                // runs.
                if !running {
                    break;
                }
                // `exit_requested` is the leave-now signal (agents-back, `/resume`, `/exit`): the
                // teardown below must run this iteration, not after the select's 50ms idle tick
                // parks the loop — that park reads as switch latency. A HANDOFF takes the leave now
                // (its next surface owns the pane). A non-handoff exit keeps the tail pass: its
                // frame gate paints the final chat frame the exit's main-screen flush shows;
                // headless keeps the tail pass so captured frames stay identical.
                if renderer.is_terminal()
                    && session.exit_requested
                    && (session.open_agents_view || session.pending_selection.is_some())
                {
                    session.exit_reason = "session_request";
                    break 'run;
                }
                if session.exit_requested && renderer.is_terminal() {
                    session.exit_reason = "session_request";
                    break;
                }
                if !renderer.is_terminal() {
                    inputs_pending = false;
                }
            } else {
                inputs_pending = false;
            }
        }
        let settle = headless_done.then(|| {
            HeadlessSettle::snapshot(&session, &view, pending.len(), wait_idle_deadline.is_some())
        });
        if let Some(settle) = settle {
            if settle.settled() {
                break;
            }
            headless_settle_pending = true;
            let deadline = headless_settle_deadline
                .get_or_insert(Instant::now() + Duration::from_millis(HEADLESS_SETTLE_TIMEOUT_MS));
            if Instant::now() >= *deadline {
                anyhow::bail!(
                    "the headless run's settle did not complete within {}ms of the plan's completion: {}",
                    HEADLESS_SETTLE_TIMEOUT_MS,
                    settle.blockers().join("; ")
                );
            }
        }

        if (!running || session.exit_requested)
            && render_deadline.is_none_or(|deadline| deadline > Instant::now())
        {
            render_deadline = Some(Instant::now());
        }
        if (session.dirty || session.wants_transcript_page(&view)) && render_deadline.is_none() {
            render_deadline = Some(Instant::now());
        }
        for deadline in [
            wait_idle_deadline,
            wait_render_deadline,
            settle_target.map(|(_, deadline)| deadline),
        ]
        .into_iter()
        .flatten()
        {
            if render_deadline.is_none_or(|armed| deadline < armed) {
                render_deadline = Some(deadline);
            }
        }
        if let Some(expiry) = session.ctrl_c_hint_expiry() {
            if render_deadline.is_none_or(|armed| expiry < armed) {
                render_deadline = Some(expiry);
            }
        }
        if let Some(expiry) = view.toasts.next_expiry() {
            if render_deadline.is_none_or(|armed| expiry < armed) {
                render_deadline = Some(expiry);
            }
        }
        if let Some(started) = anim_started {
            let next = next_spinner_deadline(started, Instant::now());
            if render_deadline.is_none_or(|armed| next < armed) {
                render_deadline = Some(next);
            }
        }
        let was_active = session.turn_active;
        // The quiet tick's arming state, snapshotted before the select: the arm future reads these
        // locals instead of borrowing the surface.
        let autocomplete_pending = view.editor.has_pending_autocomplete();
        let auto_scroll_armed = session.selection_auto_scroll_armed();
        let bash_refresh_wanted = session.kernel_bash_supported();
        let factory_refresh_wanted = session.factory_activity_supported();
        // A settle waiting out a member is pending work like the
        // autocomplete park: the gate runs at the loop top, so its
        // re-check (and the settle bound's expiry) needs this arm's
        // wake — a fully quiet select would otherwise park the
        // settle forever, and the bound itself fires only on an
        // iteration. Terminal runs never arm it (`headless_done`
        // exists only on the headless harness).
        let settle_recheck_wanted = headless_done && headless_settle_pending;
        // The window anchors at the first iteration that sees pending work: another arm's
        // wake must not restart it, or a streaming reply starves the parked request.
        quiet_tick_deadline = if autocomplete_pending || auto_scroll_armed || settle_recheck_wanted
        {
            quiet_tick_deadline.or_else(|| Some(Instant::now() + QUIET_TICK_INTERVAL))
        } else {
            None
        };
        // The reconnect driver's next attempt, parked while one is in flight (its armed instant is in
        // the past, so an unparked tick would busy-spin the loop for the attempt's duration).
        let reconnect_tick_at = match (&session.connection, &reconnect_connect) {
            (Connection::Recovering(driver), None) => Some(driver.next_attempt),
            _ => None,
        };
        let session_tick_at = match &session.connection {
            Connection::SessionPlane(state) => Some(state.next_attempt),
            _ => None,
        };
        tokio::select! {
            maybe_event = async {
                match events.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    // The reconnect driver owns the run (§10.2): the tick drives the retries.
                    None => std::future::pending().await,
                }
            } => {
                                if let Some(event) = maybe_event {
                    session.apply_client_event(event, &mut view);
                    while let Some(Ok(event)) = events.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
                        session.apply_client_event(event, &mut view);
                    }
                    let compaction_settled = std::mem::take(&mut session.compaction_settled);
                    if compaction_settled || (was_active && !session.turn_active) {
                        session.refresh_stats().await;
                        session.rebuild_tray(&mut view);
                    }
                    if let Some(current) = session.pending_rebind.take() {
                        match session
                            .attach_session(&current, crate::session_ui::DockFold::FirstFrame)
                            .await
                        {
                            Ok(()) => session.rebuild_view(
                                &mut view,
                                &crate::session_ui::RebuildKind::Rebind,
                            ),
                            Err(error) => session.note(
                                &format!("session rebind failed: {error:#}"),
                                &mut view,
                            ),
                        }
                    }
                } else {
                    // The closed stream parks its arm; a recovery already in flight owns the run,
                    // otherwise the loss is a daemon hiccup.
                    events = None;
                    session.connection_event(ConnectionEvent::ConnectionLost, &mut view);
                }
            }
            reader_death = async {
                match reader_dead.as_mut() {
                    Some(watch) => watch.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                let watch = reader_dead.take();
                if reader_death.is_ok() && watch.is_some_and(|mut watch| *watch.borrow_and_update()) {
                    // An update restart's close frame can race this signal (the reader emits the
                    // frame, then dies): drain every frame the reader already delivered before
                    // deciding, so the announced closing's own driver owns the recovery.
                    while let Some(Ok(event)) = events.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
                        session.apply_client_event(event, &mut view);
                    }
                    let direct_alive = session.client.direct_session_id().is_some();
                    session.connection_event(
                        ConnectionEvent::SupervisorDied { direct_alive },
                        &mut view,
                    );
                }
            }
            maybe_input = async {
                if ui_input_closed {
                    std::future::pending::<Option<UiInput>>().await
                } else {
                    ui_rx.recv().await
                }
            } => {
                if let Some(input) = maybe_input {
                    if matches!(input, UiInput::Key(_) | UiInput::Paste(_)) {
                        quiet_tick_deadline = None;
                    }
                    pending.push_back(input);
                } else {
                    ui_input_closed = true;
                }
            }
            maybe_theme = async {
                match theme_resolution.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_theme {
                    Some(loaded) => {
                        if !session.theme_override_applied {
                            if session.theme_preview_active {
                                session.pending_startup_theme = Some(loaded);
                            } else {
                                view.theme = loaded.theme;
                                if let Some(warning) = loaded.warning {
                                    view.push_entry(crate::chat::ChatEntry::Status {
                                        text: format!("\u{26a0} {warning}"),
                                        kind: crate::chat::StatusKind::Warning,
                                    });
                                }
                                session.dirty = true;
                            }
                        }
                    }
                    None => theme_resolution = None,
                }
            }
            maybe_note = notes_rx.recv() => {
                if let Some(note) = maybe_note {
                    session.apply_background_note(&note, &mut view);
                }
            }
            maybe_page = page_rx.recv() => {
                if let Some(note) = maybe_page {
                    session.apply_transcript_page(note, &mut view);
                }
            }
            maybe_compaction_abort = compaction_abort_rx.recv() => {
                if let Some(outcome) = maybe_compaction_abort {
                    session.apply_compaction_abort_outcome(outcome, &mut view);
                }
            }
            maybe_share = share_rx.recv() => {
                if let Some(outcome) = maybe_share {
                    session.apply_share_outcome(outcome, &mut view);
                }
            }
            maybe_update = update_rx.recv() => {
                if let Some(outcome) = maybe_update {
                    session.apply_update_note(outcome, &mut view);
                }
            }
            maybe_reload = reload_rx.recv() => {
                if let Some(outcome) = maybe_reload {
                    session.apply_reload_outcome(outcome, &mut view).await;
                }
            }
            maybe_traces_upload = traces_upload_rx.recv() => {
                if let Some(note) = maybe_traces_upload {
                    session.apply_traces_upload_note(note, &mut view);
                }
            }
            maybe_catalog = catalog_rx.recv() => {
                if let Some(update) = maybe_catalog {
                    session.apply_model_catalog(update, &mut view);
                }
            }
            maybe_auth_panel = auth_panel_rx.recv() => {
                if let Some(request) = maybe_auth_panel {
                    session.apply_auth_panel_request(request, &mut view).await;
                }
            }
            maybe_heartbeats = heartbeats_rx.recv() => {
                if let Some(update) = maybe_heartbeats {
                    session.apply_heartbeat_update(update, &mut view);
                }
            }
            maybe_bash = bash_rx.recv() => {
                if let Some(update) = maybe_bash {
                    session.apply_bash_activity(update, &mut view);
                }
            }
            maybe_factory = factory_rx.recv() => {
                if let Some(update) = maybe_factory {
                    session.apply_factory_update(update, &mut view);
                }
            }
            maybe_library = library_rx.recv() => {
                if let Some(update) = maybe_library {
                    session.apply_library_update(update, &mut view);
                }
            }
            maybe_commands = commands_rx.recv() => {
                if let Some(update) = maybe_commands {
                    session.apply_command_catalog(update, &mut view);
                }
            }
            maybe_prompt = prompt_rx.recv() => {
                if let Some(note) = maybe_prompt {
                    // Protocol corruption stays fatal exactly like the inline submit's ladder.
                    session.apply_prompt_outcome(note, &mut view).await?;
                }
            }
            _reconnect_tick = async {
                match reconnect_tick_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                match session.connection_event(ConnectionEvent::Tick, &mut view) {
                    ConnectionEffect::Exit { .. } => {
                        running = false;
                        continue;
                    }
                    ConnectionEffect::Connect { retry } => {
                        let socket_path = options.socket_path.clone();
                        let (attempt_tx, attempt_rx) = tokio::sync::oneshot::channel();
                        reconnect_connect = Some(attempt_rx);
                        tokio::spawn(async move {
                            // No outer timeout: dropping the future mid-attempt would cancel an
                            // in-flight handshake without its reader abort running (a leaked
                            // reader and socket). The leg self-bounds — every attempt carries its
                            // own budgets. The shutdown recovery's discovery waits no longer than
                            // its bound: one bounded connect+hello per poll.
                            let attempt = if retry {
                                DaemonClient::connect_with_retry(&socket_path).await
                            } else {
                                DaemonClient::connect(&socket_path).await
                            };
                            let _ = attempt_tx.send(attempt);
                        });
                    }
                    _ => {}
                }
            }
            maybe_attempt = async {
                match reconnect_connect.as_mut() {
                    Some(receiver) => receiver.await,
                    // Nothing in flight: park the arm — the type is inferred from the in-flight
                    // arm, and the tick is the only spawner (a plain `None` return would hot-spin).
                    None => std::future::pending().await,
                }
            } => {
                reconnect_connect = None;
                // The deadline check runs here too: the tick parks while an attempt is in flight,
                // so the window can never overrun its advertised bound by more than the in-flight
                // attempt's connect leg.
                if let ConnectionEffect::Exit { .. } =
                    session.connection_event(ConnectionEvent::AttemptLanded, &mut view)
                {
                    running = false;
                    continue;
                }
                let Connection::Recovering(driver) = &session.connection else {
                    continue;
                };
                let kind = driver.kind;
                match maybe_attempt {
                    Ok(Ok((client, fresh_events))) => {
                        // The reattach self-bounds (a timeout cannot cancel the failure-path
                        // client close); the budget's expiry is a RETRY outcome, never a fatal
                        // one (§10.4: a queued attach can legitimately wait out a slow restore).
                        match session.reattach_after_recovery(client, &mut view, kind).await {
                            Ok(crate::session_ui::ReattachOutcome::Attached) => {
                                // The fresh connection's event stream and loss watch replace the
                                // dead one's.
                                events = Some(fresh_events);
                                reader_dead = Some(session.client.reader_dead());
                                session.connection_event(ConnectionEvent::Reattached, &mut view);
                            }
                            Ok(crate::session_ui::ReattachOutcome::AttachBudgetExceeded) => {
                                session.connection_event(ConnectionEvent::RestoreRetry, &mut view);
                            }
                            Err(error) => {
                                if let ConnectionEffect::Exit { .. } = session.connection_event(
                                    ConnectionEvent::ReattachFailed(format!("{error:#}")),
                                    &mut view,
                                ) {
                                    running = false;
                                }
                            }
                        }
                    }
                    Ok(Err(_)) => {
                        session.connection_event(ConnectionEvent::ConnectFailed, &mut view);
                    }
                    Err(_) => {
                    }
                }
            }
            _session_reconnect_tick = async {
                match session_tick_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let ConnectionEffect::Attach(active_session_id) = session.connection_event(
                    ConnectionEvent::SessionTick {
                        active_session_id: session.active_session_id.clone(),
                    },
                    &mut view,
                ) else {
                    continue;
                };
                // The reconnect attempt's budget covers the attach alone: the surface is already
                // up and its dock holds, so the first-frame fold's bounded fetches cannot eat the
                // 10s attempt budget on a slow daemon.
                let anchor = session.reader_anchor(&view);
                let attempt = tokio::time::timeout(
                    Duration::from_secs(SESSION_RECONNECT_ATTEMPT_TIMEOUT_S),
                    session.attach_session(&active_session_id, crate::session_ui::DockFold::Held),
                )
                .await;
                match attempt {
                    Ok(Ok(())) => {
                        session.resync_view(anchor, &mut view).await;
                        session.connection_event(ConnectionEvent::SessionAttached, &mut view);
                        session.spawn_heartbeat_refresh();
                    }
                    Ok(Err(error)) => {
                        session.connection_event(
                            ConnectionEvent::SessionAttachFailed(format!("{error:#}")),
                            &mut view,
                        );
                    }
                    Err(_) => {
                        session.connection_event(
                            ConnectionEvent::SessionAttachFailed(
                                "the session re-attach attempt timed out".to_string(),
                            ),
                            &mut view,
                        );
                    }
                }
            }
            () = async {
                match quiet_tick_deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                quiet_tick_deadline = None;
                session.materialize_editor_autocomplete(&mut view);
                session.selection_auto_scroll_tick(&mut view);
            }
            () = async {
                // The 2s bash-activity poll, on its own absolute deadline and only on daemons that
                // advertise the kernel-bash registry (without the capability every fire was a
                // no-op, so the arm parks).
                if !bash_refresh_wanted {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep_until(
                    tokio::time::Instant::from_std(last_bash_refresh + ACTIVITY_POLL_INTERVAL),
                )
                .await;
            } => {
                last_bash_refresh = Instant::now();
                session.spawn_bash_activity_refresh();
                session.refresh_heartbeat_countdowns(&mut view);
            }
            () = async {
                if !factory_refresh_wanted {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep_until(
                    tokio::time::Instant::from_std(last_factory_refresh + ACTIVITY_POLL_INTERVAL),
                )
                .await;
            } => {
                last_factory_refresh = Instant::now();
                session.spawn_factory_refresh();
                // The factory page's own cadence: the all-session overview
                // refresh, gated on the mounted page alone (the dock's
                // count keeps its scoped poll above).
                if view.machines_page().is_some() {
                    session.spawn_library_overview_refresh();
                }
            }
            _frame = async {
                match render_deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                // The coalesced frame's deadline arrived: the render gate below paints the
                // accumulated state now.
            }
        }

        // OSC 7501 program status.
        if renderer.is_terminal() {
            crate::program_status::report(session.program_status(&view));
        }

        // Spinner animation: the wall clock drives the phase, not the render rate — the frame gate
        // below caps renders, and only a phase change dirties the frame.
        let animating = session.turn_active
            || view.retry.is_some()
            || view.compaction.is_some()
            || matches!(view.overlay, Some(crate::view::Overlay::ShareLoader(_)));
        if animating {
            let now = Instant::now();
            let started = *anim_started.get_or_insert(now);
            let phase = (now.duration_since(started).as_millis() / SPINNER_INTERVAL_MS) as usize;
            view.pulse_frame = phase;
            if phase != last_pulse_phase {
                session.dirty = true;
            }
            let next_phase = next_spinner_deadline(started, now);
            if render_deadline.is_none_or(|deadline| deadline > next_phase) {
                render_deadline = Some(next_phase);
            }
        } else {
            anim_started = None;
            last_pulse_phase = usize::MAX;
        }

        if session.ctrl_c_hint_expiry().is_some() {
            hint_painted = true;
        } else if hint_painted {
            session.dirty = true;
            hint_painted = false;
        }

        if view.toasts.prune_expired(Instant::now()) {
            session.dirty = true;
        }

        view.chrome.tray_override = session.tray_override(&view);

        if session.dirty {
            if let Some(renderer) = renderer.is_terminal_mut() {
                let interval_elapsed =
                    last_render_at.is_none_or(|at| at.elapsed() >= MIN_RENDER_INTERVAL);
                if interval_elapsed {
                    crate::app::draw(renderer, &mut view)?;
                    session.dirty = false;
                    last_render_at = Some(Instant::now());
                    last_pulse_phase = view.pulse_frame;
                    render_deadline = None;
                    if session.take_trim_after_frame() {
                        pa_types::memory_release::trim_freed_heap();
                    }
                } else {
                    render_deadline = Some(last_render_at.unwrap() + MIN_RENDER_INTERVAL);
                }
            } else {
                renderer.render_headless(&mut session, &mut view);
                session.dirty = false;
                last_pulse_phase = view.pulse_frame;
                render_deadline = None;
            }
        } else if render_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            render_deadline = None;
        }
        if session.exit_requested {
            session.exit_reason = "session_request";
            running = false;
        }
    }

    let handing_off = session.open_agents_view || session.pending_selection.is_some();
    if renderer.is_terminal() && !session.open_agents_view {
        session.window.retire_fetch();
        while let Ok(note) = page_rx.try_recv() {
            session.apply_transcript_page(note, &mut view);
        }
        session.collapse_transcript_window(&mut view);
    }
    if renderer.is_terminal() && !handing_off {
        exit_guard.arm_for_exit();
    }
    if session.open_agents_view || session.pending_selection.is_some() {
        session.stash_draft_for_agents_view(&view);
        if session.attach_cursor_present {
            view.stash_layout_handoff(
                &session.session_id,
                &session.attach_event_generation,
                session.last_event_sequence,
            );
        }
    }
    session.release_prompt_stash_session();
    let resume_hint = if session.open_agents_view {
        None
    } else {
        session.exit_resume_hint().await
    };
    if session.open_agents_view {
        session.detach_for_handoff();
    } else {
        session.detach_for_exit().await;
    }
    let exit_reason = session.exit_reason();
    let turn_active_at_exit = session.turn_active;
    if let Some(telemetry) = session.telemetry.clone() {
        let exit_event = async move {
            let () = telemetry
                .client_exit(exit_reason, turn_active_at_exit)
                .await;
        };
        if session.open_agents_view {
            tokio::spawn(exit_event);
        } else {
            let _ =
                tokio::time::timeout(Duration::from_millis(TELEMETRY_EXIT_TIMEOUT_MS), exit_event)
                    .await;
        }
    }
    let preserve_alt_screen = session.open_agents_view;
    let outcome = InteractiveOutcome {
        active_session_id: session.active_session_id.clone(),
        session_id: session.session_id.clone(),
        resume_hint,
        last_assistant_text: session.last_assistant_text.clone(),
        frames: renderer.finish(&mut view, preserve_alt_screen),
        clipboard_emissions: session.take_osc_emissions(),
        return_to_agents_view: preserve_alt_screen,
        agents_view_scope: session.scoped_agents_view.take(),
        selection_request: session.pending_selection,
        selection_rlm_depth: session.pending_selection_rlm_depth,
        selection_origin: session.pending_selection_origin,
        copies: std::mem::take(&mut session.copies),
        opened_urls: std::mem::take(&mut session.opened_urls),
        agents_view_notice: if waited_for_update_restart && preserve_alt_screen {
            Some(crate::update_restart_wait::DAEMON_UPDATE_RESTART_WAIT_NOTICE.to_string())
        } else {
            None
        },
        handoff_seeds: view.handoff_seeds,
    };
    if !preserve_alt_screen {
        session.client.close();
    }
    if outcome.return_to_agents_view || outcome.selection_request.is_some() {
        exit_guard.cancel();
    }
    Ok(outcome)
}

fn resolve_startup_theme_name(
    fallback: &str,
    settings: Option<&dyn crate::client_settings::ClientSettings>,
) -> String {
    settings
        .and_then(crate::client_settings::ClientSettings::theme)
        .unwrap_or_else(|| fallback.to_string())
}

/// The startup theme decision, kept off the first paint (AGENTS.md):
/// built-in names and the no-settings fallback load synchronously with no
/// I/O, while a custom name paints the `prime` placeholder immediately and
/// the resolved theme lands on the returned channel once the background
/// resolve finishes.
fn startup_theme(
    name: &str,
    settings: Option<std::sync::Arc<dyn crate::client_settings::ClientSettings>>,
) -> (
    crate::theme::LoadedTheme,
    Option<tokio::sync::mpsc::UnboundedReceiver<crate::theme::LoadedTheme>>,
) {
    if let Some(settings) = settings {
        if crate::theme::theme_name_needs_context(name) {
            let resolution = crate::app::spawn_theme_resolution(settings, name.to_string());
            return (
                crate::theme::LoadedTheme::prime_fallback(crate::theme::detect_color_mode()),
                Some(resolution),
            );
        }
        tokio::task::spawn_blocking(move || {
            let _ = settings.theme_context();
        });
    }
    (
        crate::app::load_theme_with_warning(name, &crate::theme::ThemeLoadContext::default()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinner_deadline_is_the_current_phase_edge() {
        let started = Instant::now();
        let at = |ms: u64| started + Duration::from_millis(ms);
        assert_eq!(next_spinner_deadline(started, started), at(80));
        assert_eq!(next_spinner_deadline(started, at(1)), at(80));
        assert_eq!(next_spinner_deadline(started, at(79)), at(80));
        assert_eq!(next_spinner_deadline(started, at(81)), at(160));
        assert_eq!(next_spinner_deadline(started, at(161)), at(240));
        assert_eq!(next_spinner_deadline(started, at(239)), at(240));
    }

    #[test]
    fn startup_theme_never_blocks_the_first_frame_on_a_hanging_resolver() {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(startup_theme_never_blocks_the_first_frame());
    }

    async fn startup_theme_never_blocks_the_first_frame() {
        let dir = tempfile::tempdir().expect("tempdir");
        let theme_file = dir.path().join("mytheme.json");
        std::fs::write(
            &theme_file,
            r##"{
                "name": "mytheme",
                "colors": { "accent": "#112233", "text": "#f4f4f5" }
            }"##,
        )
        .expect("theme file");
        let mode = crate::theme::detect_color_mode();
        let expected_delivered =
            crate::theme::load_theme_from_path(&theme_file, mode).expect("fixture theme parses");
        let gate = crate::client_settings::ThemeContextGate::new();
        let settings = std::sync::Arc::new(crate::client_settings::ThemeStubSettings::gated(
            Some("mytheme"),
            crate::theme::ThemeLoadContext::from_paths(vec![theme_file]),
            gate.clone(),
        ));

        let (builtin, builtin_resolution) = startup_theme("dark", Some(settings.clone()));
        assert!(builtin_resolution.is_none());
        assert!(
            builtin.warning.is_none(),
            "a built-in name loads without the resolver"
        );

        let hand_off = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::spawn(async move {
                struct ReleaseGateOnDrop(std::sync::Arc<crate::client_settings::ThemeContextGate>);
                impl Drop for ReleaseGateOnDrop {
                    fn drop(&mut self) {
                        self.0.release();
                    }
                }
                let _release = ReleaseGateOnDrop(gate.clone());

                let (loaded, resolution) = startup_theme("mytheme", Some(settings.clone()));
                let mut resolution =
                    resolution.expect("a custom name hands the resolve to the background");
                assert!(
                    loaded.warning.is_none(),
                    "the placeholder paints without the resolver's verdict"
                );
                assert_eq!(
                    loaded.theme.fg_style(crate::theme::ThemeColor::Accent).fg,
                    crate::theme::Theme::builtin("prime", mode)
                        .fg_style(crate::theme::ThemeColor::Accent)
                        .fg,
                    "the first frame paints the prime placeholder"
                );

                let entered_gate = gate.clone();
                let entered = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    tokio::task::spawn_blocking(move || {
                        entered_gate
                            .wait_until_entered_within(std::time::Duration::from_millis(600))
                    }),
                )
                .await;
                assert!(
                    matches!(entered, Ok(Ok(true))),
                    "the background resolve entered the gated settings"
                );

                gate.release();
                let delivered =
                    tokio::time::timeout(std::time::Duration::from_secs(1), resolution.recv())
                        .await;
                let loaded = delivered
                    .expect("the released resolver delivered the theme")
                    .expect("the channel stays open until the run ends");
                assert!(loaded.warning.is_none());
                assert_eq!(
                    loaded.theme.fg_style(crate::theme::ThemeColor::Accent).fg,
                    expected_delivered
                        .fg_style(crate::theme::ThemeColor::Accent)
                        .fg,
                    "the delivered theme is the resolved custom theme"
                );
            }),
        )
        .await;
        match hand_off {
            Ok(Ok(())) => {}
            Ok(Err(joined)) => panic!("the first-paint contract task panicked: {joined}"),
            Err(elapsed) => panic!(
                "the startup plan completed while the resolver still hung (first paint never awaits the theme resolve): {elapsed}"
            ),
        }
    }

    #[test]
    fn startup_theme_prefers_live_client_settings_over_stale_option() {
        let live = crate::client_settings::ThemeStubSettings::new(
            Some("custom-live"),
            crate::theme::ThemeLoadContext::default(),
        );
        assert_eq!(
            resolve_startup_theme_name("prime", Some(&live)),
            "custom-live"
        );

        let unset = crate::client_settings::ThemeStubSettings::new(
            None,
            crate::theme::ThemeLoadContext::default(),
        );
        assert_eq!(resolve_startup_theme_name("prime", Some(&unset)), "prime");
        assert_eq!(resolve_startup_theme_name("prime", None), "prime");
    }
}
