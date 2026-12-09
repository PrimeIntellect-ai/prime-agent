use crate::editor::{Editor, EditorEvent};
use crate::keys::key_event_to_id;
use crate::session::{SessionEvent, SessionStream};
use crate::theme::Theme;
use crate::view::AgentView;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal::{self};
use ratatui::Terminal;
use std::io::stdout;
use std::time::Duration;

pub struct AppOptions {
    pub theme: String,
    pub replay_delay_ms: u64,
    pub auto_exit_ms: Option<u64>,
    pub panic_after_frame: bool,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            theme: "prime".to_string(),
            replay_delay_ms: 0,
            auto_exit_ms: None,
            panic_after_frame: false,
        }
    }
}

#[must_use]
pub fn load_theme(name: &str) -> Theme {
    load_theme_with_warning(name, &crate::theme::ThemeLoadContext::default()).theme
}

#[must_use]
pub fn load_theme_with_warning(
    name: &str,
    ctx: &crate::theme::ThemeLoadContext,
) -> crate::theme::LoadedTheme {
    let mode = crate::theme::detect_color_mode();
    crate::theme::load_theme_with_context(name, mode, ctx)
}

pub fn spawn_theme_resolution(
    settings: std::sync::Arc<dyn crate::client_settings::ClientSettings>,
    name: String,
) -> tokio::sync::mpsc::UnboundedReceiver<crate::theme::LoadedTheme> {
    let (theme_tx, theme_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::task::spawn_blocking(move || {
        let context = settings.theme_context();
        let _ = theme_tx.send(load_theme_with_warning(&name, &context));
    });
    theme_rx
}

/// # Errors
///
/// Returns `Err` when the surface fails to mount or the replay loop fails; the exit restore runs
/// first, so the shell never keeps a TUI-state terminal.
pub fn run_app(
    stream: Box<dyn SessionStream>,
    options: &AppOptions,
    on_submit: Box<dyn FnMut(&str) + Send>,
) -> Result<()> {
    match run_app_surface(stream, options, on_submit) {
        Ok(()) => Ok(()),
        Err(error) => {
            crate::exit_restore::restore_terminal();
            Err(error)
        }
    }
}

fn run_app_surface(
    mut stream: Box<dyn SessionStream>,
    options: &AppOptions,
    mut on_submit: Box<dyn FnMut(&str) + Send>,
) -> Result<()> {
    crossterm::style::force_color_output(true);
    let _surface_restore = crate::exit_restore::SurfaceRestore::armed();
    // Enable Windows VT processing before raw ANSI mode writes.
    pa_types::platform::console_init();
    // The raw-mode bracket's `cfmakeraw` write clears IXON, the kernel's one trigger for
    // lifting a pending Ctrl+S stop (see the flow e2e's launch route).
    terminal::enable_raw_mode()?;
    crate::altscreen::enter()?;
    crate::enhanced_keys::enable(&mut std::io::stdout())?;
    let mut terminal = Terminal::new(crate::hyperlinks::stdout_backend())?;

    let theme = load_theme(&options.theme);
    let mut view = AgentView::new(theme);
    let mut running = true;
    let start = std::time::Instant::now();
    let mut stream_ended = false;

    loop {
        if !stream_ended {
            match stream.poll()? {
                SessionEvent::Item(item) => {
                    if let crate::session::TranscriptItem::ModelChange { provider, model_id } =
                        &item
                    {
                        view.chrome.model_id = Some(model_id.clone());
                        view.chrome.model_provider = Some(provider.clone());
                    }
                    view.push(item);
                    if options.replay_delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(options.replay_delay_ms));
                    }
                }
                SessionEvent::End => stream_ended = true,
            }
        }

        let (_w, h) = crossterm::terminal::size()?;
        view.set_terminal_rows(h);
        draw(&mut terminal, &mut view)?;
        assert!(
            !options.panic_after_frame,
            "pa-tui-replay: --panic-exit reached"
        );

        let timeout = Duration::from_millis(if stream_ended { 50 } else { 5 });
        if crossterm::event::poll(timeout)? {
            match crossterm::event::read()? {
                Event::Key(key) => {
                    handle_key(&mut view, key, &mut running, &mut *on_submit);
                }
                Event::Paste(text) => {
                    view.editor.handle_paste(&text);
                }
                _ => {}
            }
        }
        view.editor.materialize_autocomplete();
        let _ = view.editor.take_events();

        if let Some(ms) = options.auto_exit_ms {
            if start.elapsed() >= Duration::from_millis(ms) {
                running = false;
            }
        }
        if !running && stream_ended {
            break;
        }
        if !stream_ended {
            continue;
        }
        if !running {
            break;
        }
    }

    crate::exit_restore::restore_terminal();
    Ok(())
}

fn handle_key(
    view: &mut AgentView,
    key: KeyEvent,
    running: &mut bool,
    on_submit: &mut dyn FnMut(&str),
) {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        if view.editor.is_showing_autocomplete() {
            view.editor.cancel_autocomplete();
            return;
        }
        *running = false;
        return;
    }
    if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
        *running = false;
        return;
    }
    if key.code == KeyCode::Esc {
        view.editor.cancel_autocomplete();
        return;
    }
    if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
        view.cycle_detail();
        return;
    }
    let Some(id) = key_event_to_id(&key) else {
        return;
    };
    let (page_up, page_down, to_top, follow) = {
        let kb = view.editor.keybindings();
        (
            kb.matches(&id, "tui.viewport.pageUp"),
            kb.matches(&id, "tui.viewport.pageDown"),
            kb.matches(&id, "tui.viewport.top"),
            kb.matches(&id, "tui.viewport.follow"),
        )
    };
    if page_up {
        view.scroll_by(-(view.page_size() as isize));
        return;
    }
    if page_down {
        view.scroll_by(view.page_size() as isize);
        return;
    }
    if to_top {
        view.scroll_to_top();
        return;
    }
    if follow {
        view.scroll_to_bottom();
        return;
    }
    let is_paste_marker_key = false;
    let _ = is_paste_marker_key;
    view.editor.handle_input(&id);
    dispatch_events(&mut view.editor, on_submit);
}

pub fn dispatch_events(editor: &mut Editor, on_submit: &mut dyn FnMut(&str)) {
    for ev in editor.take_events() {
        match ev {
            EditorEvent::Submitted(text) => {
                editor.add_to_history(&text);
                on_submit(&text);
            }
            EditorEvent::Changed(_)
            | EditorEvent::AutocompleteToggled(_)
            | EditorEvent::ClipboardWrite(_) => {}
        }
    }
}

pub(crate) fn draw(
    terminal: &mut Terminal<crate::hyperlinks::LinkBackend>,
    view: &mut AgentView,
) -> Result<()> {
    let mounting = crate::altscreen::take_first_draw_mount();
    if mounting {
        let mut out = std::io::stdout();
        crate::altscreen::enter_queued(&mut out)?;
        crossterm::queue!(
            out,
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::Hide
        )?;
    }
    let area = terminal.size()?;
    let frame_area = ratatui::layout::Rect::new(0, 0, area.width, area.height);
    let width = area.width as usize;
    let height = area.height as usize;
    view.set_terminal_rows(area.height);
    let frame = view.render_frame(width, height);
    let cursor = view.frame_cursor();
    crate::hyperlinks::install_frame(&frame);
    // OSC 133 describes shell prompts, not alternate-screen rows. In iTerm2 it can
    // disable soft alternate-screen mode and let cursor moves clear the painted grid.
    crossterm::execute!(stdout(), terminal::BeginSynchronizedUpdate)?;
    let show_hardware_cursor = view.show_hardware_cursor;
    let painted = terminal.draw(|f| {
        let lines: Vec<ratatui::text::Line<'static>> =
            frame.iter().map(crate::markdown::to_ratatui_line).collect();
        f.render_widget(ratatui::text::Text::from(lines), frame_area);
        if show_hardware_cursor {
            if let Some((row, col)) = cursor {
                if row < height && col < width {
                    f.set_cursor_position(ratatui::layout::Position::new(col as u16, row as u16));
                }
            }
        }
    });
    if !show_hardware_cursor {
        if let Some((row, col)) = cursor {
            if row < height && col < width {
                use crossterm::cursor::MoveTo;
                crossterm::queue!(stdout(), MoveTo(col as u16, row as u16))?;
            }
        }
    }
    crossterm::execute!(stdout(), terminal::EndSynchronizedUpdate)?;
    painted?;
    if mounting {
        crate::enhanced_keys::enable(&mut stdout())?;
    }
    Ok(())
}

pub fn render_frame_text(view: &mut AgentView, width: u16, height: u16) -> Vec<String> {
    let frame = view.render_frame(width as usize, height as usize);
    frame
        .iter()
        .map(|line| {
            let mut stripped = line.clone();
            crate::osc133::strip(&mut stripped);
            crate::hyperlinks::strip_osc8(&mut stripped);
            stripped.iter().map(|s| s.content.as_str()).collect()
        })
        .collect()
}
