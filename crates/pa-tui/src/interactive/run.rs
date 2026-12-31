//! The interactive run's entry points and open routes, the terminal/headless surface loop with the
//! reconnect and settle gates, and the loop's timing constants.

use super::{
    apply_startup_chrome, check_tmux_keyboard_setup, finish_renderer, mpsc, render_headless,
    run_onboarding_phase, setup_renderer, AgentView, Connection, ConnectionEffect, ConnectionEvent,
    DaemonClient, Duration, ExitGuard, HeadlessSettle, Instant, InteractiveOptions,
    InteractiveOutcome, PaneDrive, ReconnectConnect, Renderer, Result, SelectionOrigin,
    SessionPanel, SessionSelection, SessionUi, TerminalHandoff, UiInput, UiMode, VecDeque,
    ACTIVITY_POLL_INTERVAL, SESSION_RECONNECT_ATTEMPT_TIMEOUT_S, TELEMETRY_EXIT_TIMEOUT_MS,
};
use crate::surface::TeardownMode;
use crate::suspend::SuspendTerminal;
use anyhow::Context;

/// Headless-only bound on the exit gate after [`UiInput::HeadlessDone`]: a settle member that never
/// drains would otherwise park the run forever; green settles take milliseconds.
const HEADLESS_SETTLE_TIMEOUT_MS: u64 = 60_000;

const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(16);
/// The spinner's wall-clock cadence, not the render rate.
const SPINNER_INTERVAL_MS: u128 = 80;
/// The input-idle window the quiet tick waits out before materializing parked work.
const QUIET_TICK_INTERVAL: Duration = Duration::from_millis(50);

/// The animating loader's next phase boundary, the wake the select needs
/// while a quiet turn waits out its stream: TS `Loader`'s `setInterval`
/// keeps painting the 80ms cadence through quiet turns, and this
/// boundary is that interval's timer. The wake always precedes the
/// phase change it observes — an off-by-one here parks the loop for a
/// whole boundary instead of firing at the phase edge.
fn next_spinner_deadline(started: Instant, now: Instant) -> Instant {
    // The remainder form keeps the arithmetic bounded by one phase: a
    // wide phase counter would truncate through `as usize` on 32-bit
    // targets after ~10.9 years of continuous animation and arm an
    // already-expired deadline, hot-spinning the select's wake.
    let into_phase = now.duration_since(started).as_millis() % SPINNER_INTERVAL_MS;
    now + Duration::from_millis((SPINNER_INTERVAL_MS - into_phase) as u64)
}

/// Run the interactive UI until the user exits (terminal) or the plan
/// completes (headless).
///
/// Every error return funnels through the one exit restore: an early `?`
/// between the surface mount and the deliberate tail teardown (a draw
/// failure, a key-handler transport error, a suspend/resume failure)
/// must not hand the shell a terminal still in TUI state — raw mode,
/// the alternate screen, the enhancement modes armed. The restore is
/// idempotent, so a return after the tail already ran (the startup
/// refusal path finishes the surface itself) only re-emits the two
/// unconditional tail bytes.
/// The open route for one interactive run (TS `runAgentsViewLoop`'s
/// open versus the CLI's own open): the agents-view open waits through a
/// daemon update restart (TS #2391) instead of failing the open hard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionOpenRoute {
    /// The CLI's open (`prime-agent`, `--resume`, `--attach`): a single attempt.
    Cli,
    /// The agents view's open: waits through the update-restart window and retries; `panel`
    /// mounts on open and its close returns to the agents view.
    AgentsView { panel: Option<SessionPanel> },
    /// The return from a session the run requested: the requesting session reopens with its
    /// origin panel mounted; waits through the update restart like the agents view's open.
    Origin(SelectionOrigin),
}

/// Run one interactive session (the CLI open route).
///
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

/// Run one interactive session opened from the agents view (see
/// [`SessionOpenRoute::AgentsView`]).
///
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

/// Reopen the session that requested the session just left (see [`SessionOpenRoute::Origin`]).
///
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
    // The headless harness never owned the terminal, so its error returns must not run a restore.
    let owns_terminal = matches!(ui, UiMode::Terminal);
    // A terminal-mode error that fired BEFORE this surface mounted must not tear down whatever the
    // CALLER had up.
    let surface_mounted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mounted = std::sync::Arc::clone(&surface_mounted);
    match run_interactive_surface(options, ui, route, mounted).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            // The adopting surface owns the release even when it fails before mounting; a
            // fresh-pane pre-mount failure has nothing to release.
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

/// The `SubmitAndSettle` barrier's daemon round trip: submit the message
/// as a `prompt_and_wait`, then read the session's event sequence through
/// `get_rlm_children` — the one read-only command that reports it. Both
/// requests are bounded by `timeout_ms`.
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

/// The steps after folding a batch of daemon frames.
async fn after_client_events(session: &mut SessionUi, view: &mut AgentView, was_active: bool) {
    // A settled turn or compaction refreshes the tray's context usage.
    let compaction_settled = std::mem::take(&mut session.compaction_settled);
    if compaction_settled || (was_active && !session.run_busy()) {
        session.refresh_stats().await;
        session.rebuild_tray(view);
    }
    // A `session_binding` supersede notice: the session lives under a new active id, so re-attach
    // to it — the transcript rebuilds from the snapshot (silent, no banner). A failed re-attach
    // changes nothing (the old one detaches only after a new attach succeeds); the next supersede
    // notice or submit-path retry re-attaches once a worker can serve the session.
    if let Some(current) = session.pending_rebind.take() {
        match session
            .attach_session(&current, crate::session_ui::DockFold::FirstFrame)
            .await
        {
            Ok(()) => session.rebuild_view(view, &crate::session_ui::RebuildKind::Rebind),
            Err(error) => session.note(&format!("session rebind failed: {error:#}"), view),
        }
    }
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
    let (session_name_tx, mut session_name_rx) =
        mpsc::unbounded_channel::<crate::session_ui::SessionNameNote>();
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
    // Off-loop slash commands report their landed daemon work here; the loop folds it.
    let (command_tx, mut command_rx) =
        mpsc::unbounded_channel::<crate::session_ui::CommandOutcome>();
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
    view.mermaid_mode = options.mermaid_mode;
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
        // A chat opens at the persisted `chatDetail` level; an unset store reads as the collapsed
        // `overview` startup level (operator directive 2026-09-28).
        view.detail = crate::chat::Detail::from_wire_name(&settings.chat_detail());
    }
    apply_startup_chrome(&mut view, &options);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiInput>();
    // Headless verification runs capture the OSC 52 clipboard channel instead of the plain pipes.
    let headless = matches!(ui, UiMode::Headless(_));
    // A panic between the mount below and the deliberate teardown must still hand the terminal
    // back whole: the unwind guard fires the one exit restore (a set_hook cannot — tokio catches
    // task panics).
    let _surface_restore = crate::exit_restore::SurfaceRestore::armed();
    let mut renderer = setup_renderer(
        ui,
        ui_tx,
        exit_guard.clone(),
        options.fullscreen_mouse,
        &surface_mounted,
    )?;
    // The host terminal's image protocol is probed once at mount — a resize later refreshes
    // the cell pixel size through the same setter. Headless runs never detect a protocol.
    if renderer.is_terminal() {
        view.set_image_surface(
            crate::terminal_image::detect_image_protocol(),
            crate::terminal_image::terminal_cell_px(),
        );
    }
    // The startup chrome paints before the session loads only for a NEW
    // chat (TS `ui.start()` renders the banner once before the session
    // loads): the startup chrome carries the zero dock a fresh session
    // mounts (`apply_startup_chrome`), so the placeholder frame never
    // reflows when the attach lands. A direct open into an existing
    // session holds the previous surface instead (TS attaches BEFORE
    // the chat mounts — main.ts and the agents view construct the chat
    // over an already-attached connection whose `getInitialSnapshot`
    // is cached, so the first visible frame is the content): the queued
    // clear rides the first draw's single flush, which carries the
    // complete frame — no splash flash, no panel appearing late over a
    // half-open view.
    //
    // The same predicate names the surface the opening phase below may
    // repaint: a NEW chat's chrome already mounted (its echo frames
    // paint at the frame scheduler's cadence), while a held surface
    // (a direct open into an existing session) and headless capture
    // runs never paint during the open — the first draw stays the
    // open's content frame.
    let opening_paints = !headless
        && matches!(
            &options.session,
            SessionSelection::New | SessionSelection::NewChild { .. }
        );
    if opening_paints {
        if let Some(renderer) = renderer.terminal_mut() {
            crate::app::draw(renderer, &mut view)?;
        }
    }
    // The startup open (TS `runAgentsViewLoop` -> `openAgentsViewSession`,
    // TS #2391): an agents-view open that lands while the daemon prepares an
    // update restart waits through the restart window (bounded, 500ms retry
    // cadence, the attached-session reconnect budget) and retries against
    // the successor instead of failing the open; the CLI route keeps the
    // single attempt. The first attempt reuses the pre-mount connection; a
    // retry reconnects fresh. Only the open waits — once the session is up,
    // the reconnect loop owns the mid-chat restart window.
    //
    // The open runs as a BACKGROUND task: the opening phase below serves
    // keystrokes while it completes. TS `init()` runs `ui.start()` (the
    // input surface is live) and awaits `rebindCurrentSession()` on an
    // already-serving event loop; the port's old shape ran the whole open
    // pipeline before the run loop took its first input, so time-to-type
    // waited on the create, the attach, the dock folds, and every daemon
    // readiness behind them (the operator's input-latency report: first
    // frame 40-52ms, keystroke echo ~250ms later warm, ~0.6-1.6s cold).
    let mut first_connection = Some((client, events));
    let mut open_task = {
        let options = options.clone();
        let notes_tx = notes_tx.clone();
        let compaction_abort_tx = compaction_abort_tx.clone();
        let session_name_tx = session_name_tx.clone();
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
        let command_tx = command_tx.clone();
        let page_tx = page_tx.clone();
        let waits_through_update_restart = !matches!(route, SessionOpenRoute::Cli);
        tokio::spawn(async move {
            crate::update_restart_wait::wait_through_update_restart(
                waits_through_update_restart,
                crate::update_restart_wait::DAEMON_UPDATE_RESTART_OPEN_WAIT_MS,
                crate::update_restart_wait::DAEMON_UPDATE_RESTART_OPEN_RETRY_MS,
                || {
                    // The attempt future owns everything it touches (an
                    // `async move` over clones taken here): an `FnMut`
                    // closure's captures may not escape into the returned
                    // future, so the synchronous body moves the pieces out
                    // instead.
                    let first = first_connection.take();
                    let options = options.clone();
                    let notes_tx = notes_tx.clone();
                    let compaction_abort_tx = compaction_abort_tx.clone();
                    let session_name_tx = session_name_tx.clone();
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
                    let command_tx = command_tx.clone();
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
                            session_name_tx,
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
                                command_outcomes: command_tx,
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
    // The opening phase: the input surface serves keystrokes while the
    // open task runs (AGENTS.md "Performance and the critical path": the
    // input box mounts and accepts keystrokes without waiting on
    // daemon/kernel/config readiness that is not user-visible work).
    // Editor-level keys echo into the mounted startup chrome at the frame
    // scheduler's cadence; everything else (submits, commands, overlay
    // keys) queues in `pending` — the same deque the run loop drains —
    // so typed-ahead is delivered, in order, the moment the open lands:
    // never lost, never errored. The open's own result (success or the
    // daemon-refusal arms below) is unchanged; only the WAIT moved off
    // the input path.
    //
    // ORDERING (the contract the headless plans pin): the editor always
    // holds a PREFIX of the user's input stream. The first input that
    // must queue (a submit, an overlay key, a mouse report) parks the
    // echo path for the rest of the phase — every later input queues
    // behind it, so a typed `H` can never land in the editor ahead of a
    // queued `ctrl+home` the user pressed first.
    let mut pending: VecDeque<UiInput> = VecDeque::new();
    // Base parity for the stash restore (finding #3): a session-reopen
    // launch (Resume/Attach — the shape that can carry a stashed draft)
    // never accepts typed-ahead into the editor during the open. The
    // fold's `restore_prompt_stash_on_open` gates on the editor being
    // EMPTY, so echoing into it pre-restore would silently consume the
    // restore (the draft stays stashed while the typed-ahead sits in its
    // place). A reopen's typed-ahead queues instead and dispatches
    // through the editor AFTER the fold's restore — base ordering
    // exactly. A NEW session owns no stash, so its launches keep the
    // echo path (headless new-session plans included: no stash exists to
    // protect).
    let mut echoing = matches!(
        &options.session,
        SessionSelection::New | SessionSelection::NewChild { .. }
    );
    let mut ui_input_closed = false;
    let mut last_render_at: Option<Instant> = None;
    let mut render_deadline: Option<Instant> = None;
    let mut opening_dirty = false;
    // A first-run onboarding task owns the pane BEFORE the chat surface:
    // the phase below consumes `ui_rx` itself once the open lands (it
    // needs the session, so it cannot run during the opening phase). The
    // opening loop must therefore not touch the channel on an onboarding
    // launch — the login/trace dialogs' keystrokes stay queued in the
    // channel for the phase to consume in order, exactly the base
    // ordering for this flow (the editor-level echo service below is the
    // chat chrome's surface, the pane a New chat's open actually mounts).
    let opening_serves_input = options.onboarding.is_none();
    let open_outcome = loop {
        tokio::select! {
            // The open completing is the phase's exit; the failure arms
            // below run against the same error exactly as before.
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
                        // The reader side is gone: park the arm instead of
                        // hot-spinning on the instantly-ready closed
                        // channel while the open task still runs.
                        ui_input_closed = true;
                    }
                    Some(input) => match input {
                        UiInput::Key(key) => {
                            if let Some(id) = crate::keys::key_event_to_id(&key) {
                                // `app.exit` on the empty editor (default
                                // ctrl+d) is the one exit that must not
                                // wait out the open: hand the terminal
                                // back now (the open task dies with the
                                // runtime; the daemon-side create, if it
                                // already ran, leaves a resumable session
                                // exactly like an exit right after the
                                // open). A queue already holding input
                                // keeps the exit's ordering instead: the
                                // exit dispatches with the rest.
                                if view
                                    .editor
                                    .keybindings()
                                    .matches(&id, "app.exit")
                                    && view.editor.get_text().is_empty()
                                    && echoing
                                {
                                    exit_guard.arm_for_exit();
                                    if renderer.is_terminal() {
                                        crate::program_resume::Target::Clear.report();
                                    }
                                    finish_renderer(renderer, &mut view, TeardownMode::Exit);
                                    return Ok(InteractiveOutcome {
                                        frames: Vec::new(),
                                        ..Default::default()
                                    });
                                }
                                // Pure editor keys echo now (the TS
                                // editor path) while the stream is still a
                                // clean prefix — but only when the
                                // effective keymap leaves the key to the
                                // editor fallback (finding #1): a key the
                                // post-open dispatch would claim for an
                                // app/session action keeps its normal
                                // route, queued behind the open and
                                // dispatched through the full
                                // keymap-aware ladder at the fold, instead
                                // of becoming a stray editor motion (the
                                // misroute: default `left` on the empty
                                // editor is `app.agents.back`, and a
                                // user-bound space or single char runs its
                                // bound action). The first queue parks
                                // the echo path so later keys cannot jump
                                // it.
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
                            // Geometry is order-insensitive, so the resize
                            // always applies now: the same update the run
                            // loop's resize arm performs, so the editor lays
                            // its window out against the new row count and
                            // the echo frames below paint at the new
                            // geometry instead of the stale one.
                            if let Ok((_width, height)) = crossterm::terminal::size() {
                                view.set_terminal_rows(height);
                            }
                            if renderer.is_terminal() {
                                view.set_image_surface(
                                    view.image_protocol,
                                    crate::terminal_image::terminal_cell_px(),
                                );
                            }
                            opening_dirty = true;
                        }
                        // A write boundary carries no input: the echo continues, and queued
                        // typed-ahead materializes on the run loop's tick after the open.
                        UiInput::InputChunkEnd => {}
                        other => {
                            echoing = false;
                            pending.push_back(other);
                        }
                    },
                }
                // The echo frame coalesces on the run loop's own
                // MIN_RENDER_INTERVAL: a typing burst paints as one
                // frame, a lone key paints immediately.
                if opening_paints && opening_dirty {
                    let now = Instant::now();
                    if last_render_at
                        .is_none_or(|at| now.duration_since(at) >= MIN_RENDER_INTERVAL)
                    {
                        if let Some(renderer) = renderer.terminal_mut() {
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
            // The coalesced echo frame's deadline (armed only while a
            // dirty frame waits out the render interval).
            () = async {
                match render_deadline {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }, if render_deadline.is_some() => {
                render_deadline = None;
                if let Some(renderer) = renderer.terminal_mut() {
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
            // A daemon refusal for the startup create/attach/resume: the pane hands off to the
            // agents view instead of dying to the shell; only transport/protocol failures stay
            // fatal. The unknown-session check matches the daemon's RAW refusal message exactly -
            // it must name this attach's own selector - so a selector containing the phrase could
            // not forge it.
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
                    // The handoff keeps the process alive: disarm the double-Ctrl+C watchdog.
                    exit_guard.cancel();
                    let frames = finish_renderer(renderer, &mut view, TeardownMode::Handoff);
                    return Ok(InteractiveOutcome {
                        return_to_agents_view: true,
                        agents_view_notice: Some(format!(
                            "Session {selector} is no longer running — pick a session to continue."
                        )),
                        attach_target_gone: true,
                        frames,
                        ..Default::default()
                    });
                }
            }
            // A response/handshake timeout (the daemon alive but slow at load) is a hiccup, not a
            // protocol failure: the same session-picker fallback, never a fatal exit (operator
            // directive 2026-09-24).
            if crate::daemon_client::is_daemon_timeout(&error) {
                exit_guard.cancel();
                let frames = finish_renderer(renderer, &mut view, TeardownMode::Handoff);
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
                let frames = finish_renderer(renderer, &mut view, TeardownMode::Handoff);
                return Ok(InteractiveOutcome {
                    return_to_agents_view: true,
                    agents_view_notice: Some(format!("{error:#}")),
                    frames,
                    ..Default::default()
                });
            }
            // The open wait's deadline failure is the same handoff: the guidance to retry must land
            // on the view the user came from.
            if crate::update_restart_wait::is_update_restart_deadline_error(&error) {
                exit_guard.cancel();
                let frames = finish_renderer(renderer, &mut view, TeardownMode::Handoff);
                return Ok(InteractiveOutcome {
                    return_to_agents_view: true,
                    agents_view_notice: Some(format!("{error:#}")),
                    frames,
                    ..Default::default()
                });
            }
            // The surface is already up: hand the terminal back before the CLI reports the failure.
            if renderer.is_terminal() {
                exit_guard.arm_for_exit();
            }
            finish_renderer(renderer, &mut view, TeardownMode::Exit);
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
    if renderer.is_terminal() {
        session.report_program_resume();
    }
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
    // An open that waited through the update restart says so in the session's first status row.
    if waited_for_update_restart {
        let notice = crate::update_restart_wait::DAEMON_UPDATE_RESTART_WAIT_NOTICE;
        view.push_entry(crate::chat::ChatEntry::Status {
            text: format!("\u{26a0} {notice}"),
            kind: crate::chat::StatusKind::Warning,
        });
        session.dirty = true;
    }
    // The ban-risk warning on an Anthropic subscription credential at startup.
    if let Some(provider) = session.current_model_provider().await {
        session
            .maybe_warn_anthropic_subscription_auth_if_subscribed(
                Some(provider.as_str()),
                &mut view,
            )
            .await;
    }
    // The once-per-installation telemetry disclosure (TS
    // agent-session-services): rendered as an info row here — the alt
    // screen hides any pre-TUI stderr print, so the row is the only
    // shape the user actually sees.
    session.maybe_show_telemetry_notice(&mut view);
    // TS `restorePromptStashOnOpen`: a draft stashed on the way out (a
    // previous chat view of this session left via the agents view or a
    // switch) returns to the editor when its chat reopens.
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
    // Declared above the onboarding phase: the pane's drive marks it.
    let mut headless_done = false;
    // The settle bound's deadline (see [`HEADLESS_SETTLE_TIMEOUT_MS`]).
    let mut headless_settle_deadline: Option<Instant> = None;
    let mut headless_settle_pending = false;
    // First-run onboarding owns the pane before the session screen: a ready home sees the trace
    // question alone, a not-ready home runs the full sign-in flow, and the marker gate keeps it
    // one-shot.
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
            // The exit deadline is armed from the moment the run decides to leave: no cleanup below
            // may block past it.
            exit_guard.arm_for_exit();
            session.detach_for_exit().await;
            if renderer.is_terminal() {
                crate::program_resume::Target::Clear.report();
            }
            // The user quit at the onboarding screen: still hand the terminal back.
            finish_renderer(renderer, &mut view, TeardownMode::Exit);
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
                attach_target_gone: false,
                handoff_seeds: 0,
            });
        }
    }
    if let Some(initial) = &options.initial_message {
        session
            .submit_prompt(initial, crate::session_ui::SubmitBehavior::Steer, &mut view)
            .await?;
    }

    // The fold's first frame must land before the opening phase's
    // typed-ahead queue dispatches: base painted it between the fold and
    // the first input (the select round-trip owns one frame per
    // iteration), and a pre-loaded queue would otherwise starve it — the
    // queued inputs would paint only their own deltas over a state the
    // verifier never saw rendered.
    if !pending.is_empty() && session.dirty {
        if let Some(renderer) = renderer.terminal_mut() {
            crate::app::draw(renderer, &mut view)?;
        } else {
            render_headless(&mut renderer, &mut session, &mut view);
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

        // The OSC 8 hyperlink capability settles once per run: one adoption event reports the gate.
        // The flush shutdown can wait out a slow endpoint, so the event is spawned instead of
        // awaited.
        if hyperlinks_pending {
            if let Some(telemetry) = session.telemetry.clone() {
                let enabled = crate::hyperlinks::hyperlinks_enabled();
                tokio::spawn(async move {
                    telemetry.hyperlinks_active(enabled).await;
                });
            }
            hyperlinks_pending = false;
        }

        // Drain the whole queued input batch in this one iteration (TS dispatches every event of
        // a stdin chunk): a burst applies as one batch instead of one render pass per event. A
        // WaitIdle step is a barrier: it holds at the queue head until the turn finishes.
        let mut inputs_pending = !pending.is_empty();
        while inputs_pending {
            if let Some(UiInput::WaitIdle { timeout_ms }) = pending.front() {
                let timeout_ms = *timeout_ms;
                // A parked follow-up/steering message keeps the barrier waiting until the session
                // delivers it, and so does a picked-up message whose turn is still preparing (the
                // daemon drops it from the lanes before the turn starts); a submit whose round
                // trip is still armed holds the barrier too (the async submit resolves off the
                // render path).
                if session.run_busy()
                    || !view.queued.is_empty()
                    || view.queued.starting.is_some()
                    || session.prompt_submits_in_flight() > 0
                    || session.command_in_flight()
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
                // A submit queued behind an off-loop command waits for it like typed input.
                Some(UiInput::SubmitAndSettle { text, timeout_ms })
                    if !session.command_in_flight() =>
                {
                    Some((text.clone(), *timeout_ms))
                }
                _ => None,
            } {
                // The supervisor races its response and event queues in
                // one select, so the response arriving proves nothing:
                // hold until this run has processed the settled sequence.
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
                // The render barrier: `WaitRender` holds until a frame rendered after arming
                // contains the needle; `WaitGone` holds until the newest frame cleared it (the
                // baseline is recorded at arming). The timeout note never embeds the needle:
                // quoting it would make a timed-out wait satisfy the very condition that failed.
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
            } else if session.command_in_flight()
                && matches!(
                    pending.front(),
                    Some(
                        UiInput::Key(_)
                            | UiInput::Paste(_)
                            | UiInput::Submit(_)
                            | UiInput::Mouse(_)
                            | UiInput::ScrollTop
                            | UiInput::SubmitAndSettle { .. }
                    )
                )
            {
                // An off-loop command holds the user's input queue until it folds: input replays
                // in order against the state the command leaves (a wheel turn behind `/model`
                // lands on the picker, not the transcript), while the frame, daemon events, and
                // the command's cancel keys stay live. A cancel key anywhere in the held input
                // (up to a headless barrier) cancels: input typed before it must not keep a slow
                // command alive.
                let cancel = pending
                    .iter()
                    .take_while(|input| {
                        !matches!(
                            input,
                            UiInput::WaitIdle { .. }
                                | UiInput::WaitRender { .. }
                                | UiInput::WaitGone { .. }
                                | UiInput::SettleIdle
                                | UiInput::SubmitAndSettle { .. }
                                | UiInput::HeadlessDone
                        )
                    })
                    .position(
                        |input| matches!(input, UiInput::Key(key) if session.cancels_command(key, &view)),
                    );
                if let Some(index) = cancel {
                    pending.remove(index);
                    session.cancel_command();
                } else {
                    inputs_pending = false;
                }
            } else if let Some(input) = pending.pop_front() {
                // Timing markers observe the previous frame without dirtying the view or
                // adding a select/render iteration to the measured input sequence. The render
                // count rides along: the frame capture dedupes on plain text, so restyle-only
                // renders need a separate witness.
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
                            // A daemon refusal or a connection failure on this key's request
                            // surfaces an error row and keeps the loop running with the editor
                            // state preserved — a failed request never exits the client.
                            Err(error)
                                if crate::daemon_client::is_daemon_rejection(&error)
                                    || crate::daemon_client::is_daemon_unreachable(&error) =>
                            {
                                session.error_row(&format!("{error:#}"), &mut view);
                            }
                            // Everything else (protocol corruption) stays fatal.
                            Err(error) => return Err(error),
                        }
                        // Hand the terminal to the shell and stop the process group; execution
                        // continues here once the user foregrounds the process, where the cycle
                        // re-applies raw mode, the alt screen, and SGR mouse tracking. Headless
                        // runs keep no terminal renderer, so the request is observed and dropped.
                        if session.pending_traces_login() {
                            session.run_traces_login(&mut view);
                        }
                        if session.take_suspend_request() && renderer.terminal_mut().is_some() {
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
                                    // Try to take the terminal back so the run stays usable; if
                                    // that also fails, the draw below surfaces the broken frame.
                                    let _ = renderer.resume_session();
                                    view.last_painted_placements.clear();
                                }
                            }
                        }
                        // Hand the terminal to the editor, then resume. The input reader would
                        // steal the editor's keys, so it stops (flag + join) and respawns after the
                        // resume.
                        if let Some(command) = session.take_external_editor_request() {
                            let reader = match &renderer {
                                Renderer::Terminal { context, .. } => {
                                    Some((context.ui_tx.clone(), context.exit_guard.clone()))
                                }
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
                                // SIGINT is back to default before the surface takes over.
                                if crate::suspend::supported() {
                                    use crate::suspend::SuspendSignals;
                                    let _ = signals.restore_sigint();
                                }
                                // The surface returns even when the editor run failed.
                                let resumed = TerminalHandoff {
                                    renderer: &mut renderer,
                                    view: &mut view,
                                }
                                .resume();
                                if let Err(error) = resumed {
                                    session.error_row(&format!("{error:#}"), &mut view);
                                }
                                crate::surface::spawn_reader::<UiInput>(ui_tx, exit_guard);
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
                            // A rejected submission surfaces the `⚠ Error` row and keeps the client
                            // mounted with the draft restored.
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
                        if renderer.is_terminal() {
                            // A resize may change the reported cell pixel size (fonts, Retina
                            // toggles): refresh it so pixel image geometry stays correct.
                            view.set_image_surface(
                                view.image_protocol,
                                crate::terminal_image::terminal_cell_px(),
                            );
                            // Delete any Kitty graphics the terminal is still showing BEFORE
                            // dropping the painted-placements cache: `paint_image_placements`
                            // only emits `kitty_delete_all` when the previous list is non-empty,
                            // so a stat-equal placements vector (including an empty one after a
                            // resize that leaves no images visible) would otherwise skip the
                            // delete and leave stale graphics on the new geometry.
                            let _ = crate::terminal_image::clear_image_placements(
                                view.image_protocol,
                                &mut view.kitty_image_cache,
                            );
                            // The resize redraw rewrites every cell in the new
                            // geometry; drop the cached list so the next paint
                            // re-emits every placement instead of diffing
                            // against the old coordinate system.
                            view.last_painted_placements.clear();
                        }
                    }
                    UiInput::WaitIdle { .. } | UiInput::SubmitAndSettle { .. } => {
                        unreachable!("barrier handled above")
                    }
                }
                // Paint the handled input in this iteration: the select below can otherwise wait
                // out its 50ms tick before the next draw, felt as keystroke-to-render lag. A
                // handoff paints nothing: the next surface owns the pane.
                if let Some(renderer) = renderer
                    .terminal_mut()
                    .filter(|_| !chunk_end || session.dirty)
                {
                    if !session.open_agents_view && session.pending_selection.is_none() {
                        // The inline paint must reflect tray state the handled key just armed (the
                        // Ctrl+C exit hint): the refresh below the select only reaches the frame
                        // gate, and the inline paint clears `dirty` — an idle terminal would
                        // otherwise never show the armed hint.
                        view.chrome.tray_override = session.tray_override(&view);
                        crate::app::draw(renderer, &mut view)?;
                        // The 16ms gate measures its interval from this frame.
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
                // Headless input keeps the one-step-per-iteration order the plans were written
                // against: every step renders before the next applies (the captured frame sequence
                // IS the verifier evidence). The terminal path keeps the full batch drain.
                if !renderer.is_terminal() {
                    inputs_pending = false;
                }
            } else {
                // Without this arm the drain loop would spin on the empty queue — the select
                // below would never run again, starving every render and input after the first
                // batch.
                inputs_pending = false;
            }
        }
        // The headless exit gate: the plan completed, and the run ends once every settle member
        // drains (an in-flight `/share` upload or inline auth flow holds the run open like an
        // active turn; a live terminal never ends the run on its own). The members are snapshotted
        // so the bound below can name what stuck.
        let settle = headless_done.then(|| {
            HeadlessSettle::snapshot(&session, &view, pending.len(), wait_idle_deadline.is_some())
        });
        if let Some(settle) = settle {
            if settle.settled() {
                break;
            }
            // The settle bound: the gate's wait is the harness's only unbounded one, so a member
            // that never drains fails the run with its name instead of wedging the test binary
            // forever (the CI wedge family).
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

        // An exit key must not wait out the select: the loop condition consumes
        // `running`/`exit_requested` at the NEXT wake, and the input batch's bare `break` only
        // leaves the batch. The frame arm is the one that can wake now, so a pending exit takes it
        // immediately — the tail pass paints its final frame within the same iteration.
        if (!running || session.exit_requested)
            && render_deadline.is_none_or(|deadline| deadline > Instant::now())
        {
            render_deadline = Some(Instant::now());
        }
        // The frame-wake inventory: every pending-work state whose observation needs a loop
        // iteration arms the frame deadline here, pre-select. A dirty frame (the open's first
        // paint; a keystroke's toast or hint) must not park behind a select that has no other wake.
        // The headless barriers' deadlines and the hint/toast expiry arm HERE, not after the frame
        // gate.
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
        // The animating loader's next phase boundary: every paint clears
        // the deadline it satisfied, and the boundary is the only wake a
        // quiet turn has between stream events (a running tool, a
        // provider gap, silent thinking) — without this arm the select
        // parked until the 2s bash-activity poll, freezing the spinner
        // and skipping whole seconds of the elapsed counter.
        if let Some(started) = anim_started {
            let next = next_spinner_deadline(started, Instant::now());
            if render_deadline.is_none_or(|armed| next < armed) {
                render_deadline = Some(next);
            }
        }
        let was_active = session.run_busy();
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
                    // Batch the rest of the queued frames: a stream burst applies as one
                    // transcript pass instead of one full re-layout per frame.
                    while let Some(Ok(event)) = events.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
                        session.apply_client_event(event, &mut view);
                    }
                    after_client_events(&mut session, &mut view, was_active).await;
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
                // The headless driver drops its sender once it has queued its last step, while
                // that step can still wait behind a barrier in `pending`. A closed recv is
                // always ready: polling it would keep this loop from ever parking and starve the
                // daemon reader that delivers the turn end the barrier waits for.
                if ui_input_closed {
                    std::future::pending::<Option<UiInput>>().await
                } else {
                    ui_rx.recv().await
                }
            } => {
                if let Some(input) = maybe_input {
                    // A keystroke restarts the window: the rest of a typed burst (a
                    // command plus its Enter) applies before a parked request materializes.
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
                        // The background resolve landed: swap the painted
                        // `prime` placeholder for the resolved theme unless a
                        // newer `/settings` selection or `/reload` already
                        // took effect while startup was resolving.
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
            maybe_session_name = session_name_rx.recv() => {
                if let Some(note) = maybe_session_name {
                    session.apply_session_name_note(note, &mut view);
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
                    session.apply_auth_panel_request(request, &mut view);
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
            maybe_command = command_rx.recv() => {
                if let Some(outcome) = maybe_command {
                    session.apply_command_outcome(outcome, &mut view);
                }
            }
            maybe_prompt = prompt_rx.recv() => {
                if let Some(note) = maybe_prompt {
                    // The daemon answers a prompt it started after that run's `agent_start`, and
                    // the reader queued every frame before the answer: fold them first, so the
                    // outcome lands on the run it started.
                    while let Some(Ok(event)) = events.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
                        session.apply_client_event(event, &mut view);
                    }
                    after_client_events(&mut session, &mut view, was_active).await;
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
                            // A supervisor still in its stop pass refuses the attach: like a
                            // failed connect, the daemon is not up yet, so the driver backs off
                            // quietly until the next supervisor answers or the window ends.
                            Err(error)
                                if crate::daemon_client::is_supervisor_shutting_down_rejection(
                                    &error,
                                ) =>
                            {
                                session.connection_event(ConnectionEvent::ConnectFailed, &mut view);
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
                        // The attempt leg was dropped: the next tick re-arms.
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
                        // The resynced transcript replaces the chat, then the reconnected status
                        // lands on the rebuilt chat.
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
                // The quiet tick runs only while work is actually pending: a parked editor
                // autocomplete request (suggestions resolve asynchronously after the keystroke
                // batch, so the dropdown opens only once typing pauses) or an armed selection
                // auto-scroll. An idle surface parks this arm.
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
                // The factory lane's 2s poll: the bash poll's cadence
                // and gate, armed on daemons that advertise the
                // factory lane. The poll runs whether or not the page
                // is open (the dock's factory count stays live); an
                // open page adds its selected run's watch ahead of the
                // graph inside the same serialized cycle.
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

        // OSC 7501 program status and OSC 7577 program resume.
        if renderer.is_terminal() {
            crate::program_status::report(session.program_status(&view));
            session.report_program_resume();
        }

        // Spinner animation: the wall clock drives the phase, not the render rate — the frame gate
        // below caps renders, and only a phase change dirties the frame.
        let animating = session.run_busy()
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
            // Arm the next phase boundary: without a deadline the select
            // would only wake on the 50ms tick, adding up to a full tick
            // of spinner latency to every phase change.
            let next_phase = next_spinner_deadline(started, now);
            if render_deadline.is_none_or(|deadline| deadline > next_phase) {
                render_deadline = Some(next_phase);
            }
        } else {
            anim_started = None;
            last_pulse_phase = usize::MAX;
        }

        // The Ctrl+C exit hint expires on a timer: once the window passed, the hint row repaints
        // away — the expiry's wake arm lives in the pre-select inventory, and the same
        // iteration's frame gate repaints it away.
        if session.ctrl_c_hint_expiry().is_some() {
            hint_painted = true;
        } else if hint_painted {
            session.dirty = true;
            hint_painted = false;
        }

        // The action toasts auto-dismiss on their TTL: once one goes, the overlay repaints away.
        if view.toasts.prune_expired(Instant::now()) {
            session.dirty = true;
        }

        // The tray override row follows the session's hint state on every frame. Refreshed here —
        // after the select, right before the paint — because a loop-top refresh goes stale across
        // the select's sleep: the expiry wake would repaint the hint with the pre-sleep value.
        view.chrome.tray_override = session.tray_override(&view);

        // The frame gate: at most one render per MIN_RENDER_INTERVAL_MS — every state change inside
        // the window coalesces into the next frame (a stream burst renders at most one frame per
        // tick), and a dirty state waits for the deadline arm above instead of burning a render
        // now.
        if session.dirty {
            if let Some(renderer) = renderer.terminal_mut() {
                let interval_elapsed =
                    last_render_at.is_none_or(|at| at.elapsed() >= MIN_RENDER_INTERVAL);
                if interval_elapsed {
                    crate::app::draw(renderer, &mut view)?;
                    session.dirty = false;
                    last_render_at = Some(Instant::now());
                    last_pulse_phase = view.pulse_frame;
                    render_deadline = None;
                    // The attach fold arms this once: the first frame that renders the rebuilt
                    // transcript materializes its visible window, so return that freed heap right
                    // after the frame paints instead of keeping the resume's peak resident.
                    if session.take_trim_after_frame() {
                        pa_types::memory_release::trim_freed_heap();
                    }
                } else {
                    render_deadline = Some(last_render_at.unwrap() + MIN_RENDER_INTERVAL);
                }
            } else {
                // Headless capture keeps the per-change frame sequence
                // the verifiers assert on: no wall-clock interval applies.
                // The paint bookkeeping matches the terminal's: a paint
                // satisfied the armed deadline, and the pre-select
                // inventory re-arms every wake still pending, so the
                // harness runs the terminal's wake path.
                render_headless(&mut renderer, &mut session, &mut view);
                session.dirty = false;
                last_pulse_phase = view.pulse_frame;
                render_deadline = None;
            }
        } else if render_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            // A fired deadline with nothing dirty to paint must not re-fire on every iteration
            // (the arm would return immediately): drop it. A future arm (the spinner's next phase
            // boundary) stays — the select needs that wakeup.
            render_deadline = None;
        }
        if session.exit_requested {
            session.exit_reason = "session_request";
            running = false;
        }
    }

    // The run decided to leave: arm the force-quit deadline so every cleanup step below is
    // best-effort — a wedged shutdown cannot hold the process open past it. A handoff (agents-back,
    // a `/resume` selection) is a view switch, not an exit: arming here turned a busy box's slow
    // switch into a mid-teardown process kill ("shutdown stalled; forced exit.", the live report),
    // so the deadline covers only the leaves that end this process.
    let handing_off = session.open_agents_view || session.pending_selection.is_some();
    if renderer.is_terminal() && !session.open_agents_view {
        // Leaving the run flushes only the history already loaded and contiguous with
        // the tail: an unfinished page is abandoned (dropping the task aborts its
        // request), a page that already arrived applies, and a resident run cut off
        // from the tail drops before the flush.
        session.window.retire_fetch();
        while let Ok(note) = page_rx.try_recv() {
            session.apply_transcript_page(note, &mut view);
        }
        session.collapse_transcript_window(&mut view);
    }
    if renderer.is_terminal() && !handing_off {
        exit_guard.arm_for_exit();
    }
    // A handoff stashes the live draft for the session being left; every exit releases the
    // run's binding (a held draft stays in the store for the next view).
    if session.open_agents_view || session.pending_selection.is_some() {
        session.stash_draft_for_agents_view(&view);
        // The cross-view layout handoff (view::handoff): hold the last frame's visible-window packs
        // keyed by the LATEST event sequence this run has seen, so the unchanged-session re-entry's
        // first draw reuses them. A cursor-less attach never keys (the collapsed default identity
        // could alias).
        if session.attach_cursor_present {
            view.stash_layout_handoff(
                &session.session_id,
                &session.attach_event_generation,
                session.last_event_sequence,
            );
        }
    }
    session.release_prompt_stash_session();
    // Fetch the session stats while the connection is alive, then print the resume hint after
    // teardown; the agents-view handoff never prints it, so the round-trip is dead work on that
    // path.
    let resume_hint = if session.open_agents_view {
        None
    } else {
        session.exit_resume_hint().await
    };
    // Detach explicitly so the session's attached-client count stays honest; bounded hard: a
    // wedged worker socket can never hold the exit path. The agents-view handoff fires the detach
    // in the background instead (bookkeeping must not delay the switch).
    if session.open_agents_view {
        session.detach_for_handoff();
    } else {
        session.detach_for_exit().await;
    }
    // `tui exit` (schema v1): how the run ended. Bounded the same way as the detach — telemetry
    // must never hold the exit path open. The handoff still emits the event but does not wait for
    // the flush.
    let exit_reason = session.exit_reason();
    let turn_active_at_exit = session.run_busy();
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
    // Agents-back and `/resume` hand the pane to the agents view; the alternate screen stays in
    // place for it (TS `stop({ preserveAltScreen: true })`).
    let preserve_alt_screen = session.open_agents_view;
    let intentional_exit = matches!(exit_reason, "ctrl_d" | "ctrl_c_twice" | "session_request");
    if renderer.is_terminal() && !handing_off && intentional_exit {
        crate::program_resume::Target::Clear.report();
    }
    let outcome = InteractiveOutcome {
        active_session_id: session.active_session_id.clone(),
        session_id: session.session_id.clone(),
        resume_hint,
        last_assistant_text: session.last_assistant_text.clone(),
        frames: finish_renderer(
            renderer,
            &mut view,
            if preserve_alt_screen {
                TeardownMode::Handoff
            } else {
                TeardownMode::Exit
            },
        ),
        // The headless OSC 52 capture (terminal runs wrote the sequences to stdout as they
        // happened).
        clipboard_emissions: session.take_osc_emissions(),
        return_to_agents_view: preserve_alt_screen,
        agents_view_scope: session.scoped_agents_view.take(),
        selection_request: session.pending_selection,
        selection_rlm_depth: session.pending_selection_rlm_depth,
        selection_origin: session.pending_selection_origin,
        copies: std::mem::take(&mut session.copies),
        opened_urls: std::mem::take(&mut session.opened_urls),
        // The view's status line keeps the wait notice when the chat hands back.
        agents_view_notice: if waited_for_update_restart && preserve_alt_screen {
            Some(crate::update_restart_wait::DAEMON_UPDATE_RESTART_WAIT_NOTICE.to_string())
        } else {
            None
        },
        attach_target_gone: false,
        handoff_seeds: view.handoff_seeds,
    };
    // The agents-view handoff's background detach owns this connection now; every other exit
    // closes it here.
    if !preserve_alt_screen {
        session.client.close();
    }
    // A handoff lets the process keep running: retire the watchdog. Every other completion is a
    // process exit, where the deadline dies with the process — or fires when the exit wedged,
    // which is the point.
    if outcome.return_to_agents_view || outcome.selection_request.is_some() {
        exit_guard.cancel();
    }
    Ok(outcome)
}

/// Resolve the theme name for a chat surface open/reopen: prefer the live
/// persisted setting so switching themes in `/settings` carries over when
/// reopening a chat from the agents view instead of snapping back to the
/// process-startup `options.theme`.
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
        // Built-in themes paint immediately with zero I/O, while warming the
        // package/theme context off-thread so opening `/settings` reads a warm
        // cache without ever blocking the UI task.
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

    /// The boundary the select arms is always the current phase's
    /// 80ms edge — the wake must precede the phase change it observes
    /// (an off-by-one parks the loop for a whole boundary). Samples sit
    /// at least a millisecond inside their phase because `Instant`
    /// round-trips can lose sub-millisecond ticks on the platform
    /// clock, and the phase is floored from whole milliseconds.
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

    /// The first paint must never await the custom theme's package resolve
    /// (AGENTS.md): the gated settings stand in for a wedged `npm root -g`
    /// behind `PackageManager::resolve`. The startup plan hands back the
    /// `prime` placeholder while the resolver still hangs, and the released
    /// resolver still delivers the loaded theme; a built-in name never
    /// reaches the resolver at all.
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

        // Built-in names skip the resolver entirely: no channel, no I/O.
        let (builtin, builtin_resolution) = startup_theme("dark", Some(settings.clone()));
        assert!(builtin_resolution.is_none());
        assert!(
            builtin.warning.is_none(),
            "a built-in name loads without the resolver"
        );

        // The paint path's contract, run as its own task so a regression
        // back to an awaited resolve reds the timeout instead of wedging
        // the suite (an inner assert failure reds through the join error).
        let hand_off = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::spawn(async move {
                // A panic anywhere below must not leave the parked resolver
                // wedging the runtime shutdown: the guard releases the gate
                // on the way out.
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

                // The resolve must have entered the gated settings before the
                // boundary is meaningful: a resolver that never starts reports
                // here, not as a vacuous hand-off (the wait self-bounds so the
                // parked probe cannot outlive the join).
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

                // The released resolve still delivers the loaded theme:
                // completion is awaited on the channel, the timeout only
                // bounds failure.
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
