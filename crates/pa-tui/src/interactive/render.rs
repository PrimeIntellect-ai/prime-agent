//! The render sink concern: the terminal/headless renderer, the startup chrome seeding, the tmux
//! keyboard check, the suspend-cycle terminal handoff, and the exit flush rows.

use super::{
    mpsc, terminal, AgentView, Duration, ExitGuard, HeadlessStep, InteractiveOptions, KeyEvent,
    Result, SessionUi, UiInput, UiMode,
};

/// One typed string as key events: characters become `Char` presses, `\n`
/// becomes Enter, and `\t` becomes Tab (the keys autocomplete reacts to).
fn typed_keys(text: &str) -> Vec<KeyEvent> {
    text.chars()
        .map(|c| match c {
            '\n' | '\r' => KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
            '\t' => KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            ),
            other => KeyEvent::new(
                crossterm::event::KeyCode::Char(other),
                crossterm::event::KeyModifiers::NONE,
            ),
        })
        .collect()
}

/// Seed the static chrome state for a fresh interactive run: splash version/cwd, top-bar name,
/// the `manage` hint for persisted sessions, and the zero dock a fresh session mounts.
pub(super) fn apply_startup_chrome(view: &mut AgentView, options: &InteractiveOptions) {
    view.chrome.version.clone_from(&options.version);
    view.chrome.cwd = options.cwd.to_string_lossy().to_string();
    view.chrome.chat_name = crate::chrome::display_name(&view.chrome.cwd);
    view.chrome.show_manage = !options.no_session;
    view.chrome.tray_depth = options.session_rlm_depth;
    view.chrome.activity = Some(crate::chrome::ActivityDock::default());
}

/// The tmux keyboard notice (TS `checkTmuxKeyboardSetup`): warn once per start when tmux runs
/// without `extended-keys`; a timeout or error suppresses the notice.
pub(super) async fn check_tmux_keyboard_setup() -> Option<String> {
    if std::env::var("TMUX").is_err() {
        return None;
    }
    let query = |option: &'static str| async move {
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                std::process::Command::new("tmux")
                    .args(["show", "-gv", option])
                    // No inherited fds: a probe must never hold the terminal the TUI owns —
                    // no TUI child ever holds /dev/tty.
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .output()
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(Result::ok)
        .and_then(|output| {
            if output.status.success() {
                Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
            } else {
                None
            }
        })
    };
    let extended_keys = query("extended-keys").await?;
    if extended_keys != "on" && extended_keys != "always" {
        return Some(
            "tmux extended-keys is off. Modified Enter keys may not work. Add `set -g extended-keys on` to ~/.tmux.conf and restart tmux.".to_string(),
        );
    }
    None
}

pub(super) type Renderer = crate::surface::Surface<crate::surface::SessionTerminalContext<UiInput>>;

impl crate::surface::InputMap for UiInput {
    fn key(event: KeyEvent) -> Option<Self> {
        Some(UiInput::Key(event))
    }

    fn paste(text: String) -> Self {
        UiInput::Paste(text)
    }

    fn mouse(event: crate::mouse::MouseEvent) -> Self {
        UiInput::Mouse(event)
    }

    fn resize() -> Self {
        UiInput::Resize
    }

    fn chunk_end() -> Option<Self> {
        Some(UiInput::InputChunkEnd)
    }
}

/// The renderer handoff of one suspend cycle: `stop` hands the terminal to the shell (SGR
/// mouse tracking off, alt screen left and flushed into native scrollback, raw mode off);
/// `resume` takes it back after SIGCONT with every mode re-applied.
pub(super) struct TerminalHandoff<'a> {
    pub(super) renderer: &'a mut Renderer,
    pub(super) view: &'a mut AgentView,
}

impl crate::suspend::SuspendTerminal for TerminalHandoff<'_> {
    fn stop(&mut self) -> Result<()> {
        if self.renderer.is_terminal() {
            let _ = crate::terminal_image::clear_image_placements(
                self.view.image_protocol,
                &mut self.view.kitty_image_cache,
            );
            self.view.last_painted_placements.clear();
        }
        self.renderer
            .suspend_session(|| flush_to_main_screen(self.view))
    }

    fn resume(&mut self) -> Result<()> {
        self.renderer.resume_session()?;
        self.view.last_painted_placements.clear();
        Ok(())
    }
}

pub(super) fn setup(
    ui: UiMode,
    ui_tx: mpsc::UnboundedSender<UiInput>,
    exit_guard: ExitGuard,
    mouse: bool,
    surface_mounted: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<Renderer> {
    match ui {
        UiMode::Terminal => crate::surface::mount_session_terminal::<UiInput>(
            ui_tx,
            exit_guard,
            mouse,
            surface_mounted,
        ),
        UiMode::Headless(plan) => {
            if mouse {
                crate::mouse_tracking::enable(&mut std::io::stdout())?;
            }
            let width = plan.width;
            let height = plan.height;
            tokio::spawn(async move {
                for step in plan.steps {
                    match step {
                        HeadlessStep::Submit(text) => {
                            if ui_tx.send(UiInput::Submit(text)).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::SubmitAndSettle { text, timeout_ms } => {
                            if ui_tx
                                .send(UiInput::SubmitAndSettle { text, timeout_ms })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HeadlessStep::Type(text) => {
                            for key in typed_keys(&text) {
                                if ui_tx.send(UiInput::Key(key)).is_err() {
                                    return;
                                }
                            }
                        }
                        HeadlessStep::Paste(text) => {
                            if ui_tx.send(UiInput::Paste(text)).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::SettleIdle => {
                            if ui_tx.send(UiInput::SettleIdle).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::WaitIdle { timeout_ms } => {
                            if ui_tx.send(UiInput::WaitIdle { timeout_ms }).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::WaitRender { needle, timeout_ms } => {
                            if ui_tx
                                .send(UiInput::WaitRender { needle, timeout_ms })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HeadlessStep::WaitGone { needle, timeout_ms } => {
                            if ui_tx
                                .send(UiInput::WaitGone { needle, timeout_ms })
                                .is_err()
                            {
                                return;
                            }
                        }
                        HeadlessStep::WaitMs(ms) => {
                            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                        }
                        HeadlessStep::ScrollTop => {
                            if ui_tx.send(UiInput::ScrollTop).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::Mouse(sequence) => {
                            if crate::mouse_tracking::active()
                                && crate::mouse::is_mouse_sequence(&sequence)
                            {
                                if let Some(event) = crate::mouse::parse_sgr_mouse_event(&sequence)
                                {
                                    if ui_tx.send(UiInput::Mouse(event)).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        HeadlessStep::Timestamp(sender) => {
                            if ui_tx.send(UiInput::Timestamp(sender)).is_err() {
                                return;
                            }
                        }
                        HeadlessStep::Key(key) => {
                            if ui_tx.send(UiInput::Key(key)).is_err() {
                                return;
                            }
                        }
                    }
                }
                let _ = ui_tx.send(UiInput::HeadlessDone);
            });
            Ok(Renderer::headless(width, height))
        }
    }
}

/// Leave the alternate screen and paint the accumulated inline layout onto the main screen.
fn flush_to_main_screen(view: &mut AgentView) -> Result<()> {
    use std::io::Write;
    crate::altscreen::leave()?;
    if !exit_flush_enabled() {
        return Ok(());
    }
    let (width, height) = terminal::size()?;
    let mut out = std::io::stdout();
    view.stream_flush_to(&mut out, width as usize, height as usize)?;
    out.flush()?;
    Ok(())
}

pub(super) fn finish_renderer(
    renderer: Renderer,
    view: &mut AgentView,
    mode: crate::surface::TeardownMode,
) -> Vec<String> {
    if matches!(mode, crate::surface::TeardownMode::Exit) && renderer.is_terminal() {
        let _ = crate::terminal_image::clear_image_placements(
            view.image_protocol,
            &mut view.kitty_image_cache,
        );
        view.last_painted_placements.clear();
    }
    renderer.finish_session(mode, || flush_to_main_screen(view))
}

pub(super) fn render_headless_pane(renderer: &mut Renderer, view: &mut AgentView) {
    let Some((width, height)) = renderer.headless_dimensions() else {
        return;
    };
    let text = crate::app::render_frame_text(view, width, height).join("\n");
    renderer.capture(text);
}

pub(super) fn render_headless(
    renderer: &mut Renderer,
    session: &mut SessionUi,
    view: &mut AgentView,
) {
    let Some((width, height)) = renderer.headless_dimensions() else {
        return;
    };
    let text = crate::app::render_frame_text(view, width, height).join("\n");
    if std::env::var("PA_TUI_DEBUG_EVENTS").is_ok() {
        eprintln!(
            "[tui-frame] len={} has_second={} has_again={}",
            text.len(),
            text.contains("second turn"),
            text.contains("again")
        );
    }
    renderer.capture(text);
    session.dirty = false;
}

/// Encode the flushed rows into `buffer` as one write: each row starts at column 0 (`\r`, required
/// because raw mode maps `\n` to a bare line feed), rows are joined with CRLF, and a trailing CRLF
/// parks the cursor below the frame so whatever prints next starts on a fresh line.
pub(crate) fn write_flush_rows(buffer: &mut String, rows: &[crate::Line]) {
    for row in rows {
        buffer.push('\r');
        // An image-placement row is written raw: styling or padding would corrupt the placement.
        let raw: String = row.iter().map(|span| span.content.as_str()).collect();
        if crate::terminal_image::is_image_line(&raw) {
            buffer.push_str(&raw);
        } else {
            buffer.push_str(&crate::ansi::line_to_ansi(row));
        }
        buffer.push_str("\r\n");
    }
}

/// The main-screen exit flush is on unless `PRIME_AGENT_TUI_EXIT_FLUSH=0` opts out.
fn exit_flush_enabled() -> bool {
    std::env::var_os("PRIME_AGENT_TUI_EXIT_FLUSH").is_none_or(|value| value != "0")
}
