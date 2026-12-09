use anyhow::Result;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use std::io::stdout;
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// # Errors
///
/// Returns `Err` when writing the enter sequence to stdout fails.
pub fn enter() -> Result<()> {
    if !ACTIVE.swap(true, Ordering::SeqCst) {
        crossterm::execute!(stdout(), EnterAlternateScreen)?;
    }
    Ok(())
}

pub(crate) fn arm_first_draw_mount() {
    MOUNT_ARMED.store(true, Ordering::SeqCst);
}

/// # Errors
///
/// Returns `Err` when writing the enter sequence to the caller's buffer fails.
pub(crate) fn enter_queued(out: &mut std::io::Stdout) -> anyhow::Result<()> {
    if !ACTIVE.swap(true, Ordering::SeqCst) {
        crossterm::queue!(out, EnterAlternateScreen)?;
    }
    Ok(())
}

pub(crate) fn take_first_draw_mount() -> bool {
    MOUNT_ARMED.swap(false, Ordering::SeqCst)
}

static MOUNT_ARMED: AtomicBool = AtomicBool::new(false);

/// # Errors
///
/// Returns `Err` when writing the alternate-screen leave sequence to stdout fails.
pub fn leave() -> Result<()> {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        crossterm::execute!(stdout(), LeaveAlternateScreen)?;
    }
    Ok(())
}

pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

pub(crate) fn force_leave(out: &mut std::io::Stdout) {
    ACTIVE.store(false, Ordering::SeqCst);
    let _ = crossterm::execute!(out, LeaveAlternateScreen);
}
