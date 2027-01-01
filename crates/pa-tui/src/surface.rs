//! Shared terminal/headless surface storage, input dispatch, and mount/finish recipes.

use anyhow::Result;
use crossterm::event::{Event, KeyEvent};
use ratatui::Terminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Maps common reader events to a view's typed inputs. Returning `None` from `key` or `chunk_end`
/// ignores that event and keeps the reader alive. `ExitGuard::observe_key` runs before `key`.
pub(crate) trait InputMap: Sized + Send + 'static {
    fn key(event: KeyEvent) -> Option<Self>;
    fn paste(text: String) -> Self;
    fn mouse(event: crate::mouse::MouseEvent) -> Self;
    fn resize() -> Self;
    fn chunk_end() -> Option<Self>;
}

/// Terminal or headless storage shared by the session and agents views.
pub(crate) enum Surface<C> {
    Terminal {
        term: Terminal<crate::hyperlinks::LinkBackend>,
        context: C,
    },
    Headless {
        width: u16,
        height: u16,
        frames: Vec<String>,
        renders: usize,
    },
}

/// Session-only terminal state needed to restart the reader around an external editor.
pub(crate) struct SessionTerminalContext<I> {
    pub(crate) mouse: bool,
    pub(crate) ui_tx: mpsc::UnboundedSender<I>,
    pub(crate) exit_guard: crate::exit_guard::ExitGuard,
}

/// Agents-only cursor preference.
pub(crate) struct AgentsTerminalContext {
    pub(crate) show_hardware_cursor: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum TeardownMode {
    Handoff,
    Exit,
}

impl<C> Surface<C> {
    pub(crate) fn headless(width: u16, height: u16) -> Self {
        Self::Headless {
            width,
            height,
            frames: Vec::new(),
            renders: 0,
        }
    }

    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal { .. })
    }

    pub(crate) fn terminal_mut(&mut self) -> Option<&mut Terminal<crate::hyperlinks::LinkBackend>> {
        match self {
            Self::Terminal { term, .. } => Some(term),
            Self::Headless { .. } => None,
        }
    }

    pub(crate) fn headless_dimensions(&self) -> Option<(u16, u16)> {
        match self {
            Self::Terminal { .. } => None,
            Self::Headless { width, height, .. } => Some((*width, *height)),
        }
    }

    pub(crate) fn capture(&mut self, text: String) {
        if let Self::Headless {
            frames, renders, ..
        } = self
        {
            *renders += 1;
            if frames.last().map(String::as_str) != Some(text.as_str()) {
                frames.push(text);
            }
        }
    }

    pub(crate) fn headless_renders(&self) -> usize {
        match self {
            Self::Headless { renders, .. } => *renders,
            Self::Terminal { .. } => 0,
        }
    }

    pub(crate) fn headless_frames(&self) -> Option<&[String]> {
        match self {
            Self::Headless { frames, .. } => Some(frames),
            Self::Terminal { .. } => None,
        }
    }
}

impl<I> Surface<SessionTerminalContext<I>> {
    /// Session finish recipe: release the probe, stop/drain input, release modes, then hand off or
    /// flush. The callback remains owned by the session view.
    pub(crate) fn finish_session(
        self,
        mode: TeardownMode,
        flush_to_main_screen: impl FnOnce() -> Result<()>,
    ) -> Vec<String> {
        if matches!(mode, TeardownMode::Exit) && self.is_terminal() {
            crate::enhanced_keys::release_for_exit();
        }
        crate::input::request_reader_stop();
        match mode {
            TeardownMode::Handoff => {
                crate::enhanced_keys::drain_for_handoff(&mut std::io::stdout());
            }
            TeardownMode::Exit => crate::enhanced_keys::drain(&mut std::io::stdout()),
        }
        let _ = crate::mouse_tracking::disable(&mut std::io::stdout());
        let _ = crate::enhanced_keys::disable(&mut std::io::stdout());
        match (self, mode) {
            (Self::Terminal { term, .. }, TeardownMode::Handoff) => {
                drop(term);
                let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Hide);
                Vec::new()
            }
            (Self::Terminal { .. }, TeardownMode::Exit) => {
                let _ = flush_to_main_screen();
                crate::exit_restore::terminal_release_tail(&mut std::io::stdout());
                Vec::new()
            }
            (Self::Headless { frames, .. }, TeardownMode::Handoff | TeardownMode::Exit) => frames,
        }
    }

    pub(crate) fn suspend_session(
        &mut self,
        flush_to_main_screen: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Terminal { .. } => {
                let _ = crate::mouse_tracking::disable(&mut std::io::stdout());
                let _ = crate::enhanced_keys::disable(&mut std::io::stdout());
                flush_to_main_screen()?;
                crate::exit_restore::terminal_release_tail(&mut std::io::stdout());
                Ok(())
            }
            Self::Headless { .. } => Ok(()),
        }
    }

    pub(crate) fn resume_session(&mut self) -> Result<()> {
        match self {
            Self::Terminal { term, context } => {
                crossterm::terminal::enable_raw_mode()?;
                crate::altscreen::enter()?;
                let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Hide);
                crate::enhanced_keys::enable(&mut std::io::stdout())?;
                if context.mouse {
                    crate::mouse_tracking::enable(&mut std::io::stdout())?;
                }
                term.clear()?;
                Ok(())
            }
            Self::Headless { .. } => Ok(()),
        }
    }
}

impl Surface<AgentsTerminalContext> {
    /// Agents finish recipe: terminal drop precedes reader stop; headless finish has no cleanup.
    pub(crate) fn finish_agents(self, mode: TeardownMode) -> Vec<String> {
        match (self, mode) {
            (Self::Terminal { term, .. }, mode) => {
                drop(term);
                crate::input::request_reader_stop();
                match mode {
                    TeardownMode::Handoff => {
                        let mut out = std::io::stdout();
                        let _ = crate::enhanced_keys::disable(&mut out);
                        let _ = crate::mouse_tracking::disable(&mut out);
                        let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::Hide);
                    }
                    TeardownMode::Exit => crate::exit_restore::restore_terminal(),
                }
                Vec::new()
            }
            (Self::Headless { frames, .. }, TeardownMode::Handoff | TeardownMode::Exit) => frames,
        }
    }
}

/// Session terminal mount recipe. Its first-draw alt-screen mount remains armed rather than
/// written, and its optional mouse mode precedes enhanced-key setup.
pub(crate) fn mount_session_terminal<M: InputMap>(
    ui_tx: mpsc::UnboundedSender<M>,
    exit_guard: crate::exit_guard::ExitGuard,
    mouse: bool,
    surface_mounted: &Arc<AtomicBool>,
) -> Result<Surface<SessionTerminalContext<M>>> {
    pa_types::platform::console_init();
    crossterm::terminal::enable_raw_mode()?;
    surface_mounted.store(true, Ordering::SeqCst);
    crate::altscreen::arm_first_draw_mount();
    if mouse {
        crate::mouse_tracking::enable(&mut std::io::stdout())?;
    }
    crate::enhanced_keys::enable(&mut std::io::stdout())?;
    spawn_reader::<M>(ui_tx.clone(), exit_guard.clone());
    let term = Terminal::new(crate::hyperlinks::stdout_backend())?;
    Ok(Surface::Terminal {
        term,
        context: SessionTerminalContext {
            mouse,
            ui_tx,
            exit_guard,
        },
    })
}

/// Agents terminal mount recipe. It enters the alternate screen immediately and queues clear/hide
/// only after the terminal backend exists.
pub(crate) fn mount_agents_terminal<M: InputMap>(
    ui_tx: mpsc::UnboundedSender<M>,
    exit_guard: crate::exit_guard::ExitGuard,
    surface_mounted: &Arc<AtomicBool>,
    show_hardware_cursor: bool,
) -> Result<Surface<AgentsTerminalContext>> {
    pa_types::platform::console_init();
    crossterm::terminal::enable_raw_mode()?;
    surface_mounted.store(true, Ordering::SeqCst);
    crate::altscreen::enter()?;
    crate::enhanced_keys::enable(&mut std::io::stdout())?;
    crate::mouse_tracking::enable(&mut std::io::stdout())?;
    spawn_reader::<M>(ui_tx, exit_guard);
    let term = Terminal::new(crate::hyperlinks::stdout_backend())?;
    crossterm::queue!(
        std::io::stdout(),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::Hide
    )?;
    Ok(Surface::Terminal {
        term,
        context: AgentsTerminalContext {
            show_hardware_cursor,
        },
    })
}

/// Start the shared paste-aware reader. The mapping is static and view-specific; key guards observe
/// the original event before either view converts or filters it.
pub(crate) fn spawn_reader<M: InputMap>(
    ui_tx: mpsc::UnboundedSender<M>,
    exit_guard: crate::exit_guard::ExitGuard,
) {
    crate::input::spawn_paste_aware_reader(move |input| {
        dispatch_reader_input::<M>(&ui_tx, &exit_guard, input)
    });
}

fn dispatch_reader_input<M: InputMap>(
    ui_tx: &mpsc::UnboundedSender<M>,
    exit_guard: &crate::exit_guard::ExitGuard,
    input: crate::input::ReaderInput,
) -> bool {
    match input {
        crate::input::ReaderInput::BurstPaste(text) => ui_tx.send(M::paste(text)).is_ok(),
        crate::input::ReaderInput::ChunkEnd => {
            M::chunk_end().is_none_or(|input| ui_tx.send(input).is_ok())
        }
        crate::input::ReaderInput::Mouse(report) => {
            if crate::mouse_tracking::active() {
                ui_tx.send(M::mouse(report)).is_ok()
            } else {
                true
            }
        }
        crate::input::ReaderInput::Event(event) => match event {
            Event::Key(key) => {
                exit_guard.observe_key(&key);
                M::key(key).is_none_or(|input| ui_tx.send(input).is_ok())
            }
            Event::Paste(text) => ui_tx.send(M::paste(text)).is_ok(),
            Event::Mouse(mouse) => {
                if !crate::mouse_tracking::active() {
                    return true;
                }
                crate::mouse::from_crossterm(mouse)
                    .is_none_or(|event| ui_tx.send(M::mouse(event)).is_ok())
            }
            Event::Resize(..) => ui_tx.send(M::resize()).is_ok(),
            Event::FocusGained | Event::FocusLost => true,
        },
    }
}
