//! Process-wide alternate-screen ownership.
//!
//! The alternate screen is handed between in-process TUI surfaces: a view switch adopts the
//! screen instead of leaving and re-entering it. The screen is entered once at the first surface
//! and left once at the real exit; a view switch is a full repaint of the same buffer.

use anyhow::Result;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use std::io::{stdout, IsTerminal};
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Enter the alternate screen unless the previous surface already did and handed it off (no
/// sequence is written when the screen is already active).
///
/// # Errors
///
/// Returns `Err` when writing the enter sequence to stdout fails.
pub fn enter() -> Result<()> {
    let mut out = stdout();
    if out.is_terminal() {
        if let Err(error) = crate::stderr_isolation::mount() {
            let _ = crossterm::terminal::disable_raw_mode();
            return Err(error.into());
        }
    }
    if !ACTIVE.swap(true, Ordering::SeqCst) {
        if let Err(error) = crossterm::execute!(out, EnterAlternateScreen) {
            ACTIVE.store(false, Ordering::SeqCst);
            let _ = crate::stderr_isolation::release();
            return Err(error.into());
        }
    }
    Ok(())
}

/// Arm the interactive surface's first-draw mount: the alt-screen enter, the queued clear, and
/// the cursor hide ride the FIRST draw's single flush — a direct open paints nothing until its
/// first frame is ready, so the shell stays visible through the attach.
pub(crate) fn arm_first_draw_mount() {
    MOUNT_ARMED.store(true, Ordering::SeqCst);
}

/// Queue the alternate-screen enter for the caller's flush: the enter, the clear, and the frame
/// must land in ONE flush — an enter that flushes alone switches to the blank alternate buffer
/// ahead of the frame that fills it.
///
/// # Errors
///
/// Returns `Err` when writing the enter sequence to the caller's buffer fails.
pub(crate) fn enter_queued(out: &mut std::io::Stdout) -> anyhow::Result<()> {
    if out.is_terminal() {
        if let Err(error) = crate::stderr_isolation::mount() {
            let _ = crossterm::terminal::disable_raw_mode();
            return Err(error.into());
        }
    }
    if !ACTIVE.swap(true, Ordering::SeqCst) {
        if let Err(error) = crossterm::queue!(out, EnterAlternateScreen) {
            ACTIVE.store(false, Ordering::SeqCst);
            let _ = crate::stderr_isolation::release();
            return Err(error.into());
        }
    }
    Ok(())
}

/// Take the armed mount (the first draw after the setup owns it).
pub(crate) fn take_first_draw_mount() -> bool {
    MOUNT_ARMED.swap(false, Ordering::SeqCst)
}

static MOUNT_ARMED: AtomicBool = AtomicBool::new(false);

/// Leave the alternate screen. A no-op when the screen is not active, so a teardown that runs
/// after another surface already left it cannot emit a stray restore.
///
/// # Errors
///
/// Returns `Err` when writing the alternate-screen leave sequence to stdout fails.
pub fn leave() -> Result<()> {
    let write = if ACTIVE.swap(false, Ordering::SeqCst) {
        crossterm::execute!(stdout(), LeaveAlternateScreen).map_err(anyhow::Error::from)
    } else {
        Ok(())
    };
    let restore = crate::stderr_isolation::release();
    write?;
    restore?;
    Ok(())
}

/// Whether the process owns the alternate screen (the preserve-handoff state an incoming surface
/// inherits: a run entering on an active alt screen owns its release).
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Leave the alternate screen unconditionally (the exit restore's last-line-of-defense):
/// surfaces that mounted the screen outside the ownership module must not keep the alt buffer up
/// after the process dies — `?1049l` on a primary-screen terminal is a no-op.
pub(crate) fn force_leave(out: &mut std::io::Stdout) {
    ACTIVE.store(false, Ordering::SeqCst);
    let _ = crossterm::execute!(out, LeaveAlternateScreen);
    let _ = crate::stderr_isolation::release();
}

#[cfg(all(test, unix))]
mod tests {
    use super::{enter, enter_queued, leave};
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "PA_TUI_ALTSCREEN_STDERR_CHILD";
    const REDIRECTED_ENV: &str = "PA_TUI_ALTSCREEN_STDERR_REDIRECTED";
    const TEST_PATH: &str = "altscreen::tests::mounted_stderr_is_suppressed_and_restored";

    fn write_stderr(text: &[u8]) {
        std::io::stderr()
            .lock()
            .write_all(text)
            .expect("write mounted stderr probe");
    }

    fn slave_stdio(slave: &OwnedFd) -> Stdio {
        slave.try_clone().expect("clone pty slave").into()
    }

    #[test]
    fn mounted_stderr_is_suppressed_and_restored() {
        if std::env::var_os(REDIRECTED_ENV).is_some() {
            enter().expect("enter with redirected stderr");
            write_stderr(b"redirected-stderr-visible|");
            leave().expect("leave with redirected stderr");
            return;
        }
        if std::env::var_os(CHILD_ENV).is_some() {
            enter().expect("enter alternate screen");
            write_stderr(b"hidden-enter|");
            leave().expect("leave alternate screen");
            write_stderr(b"visible-leave|");

            let mut out = std::io::stdout();
            enter_queued(&mut out).expect("queue alternate-screen entry");
            out.flush().expect("flush alternate-screen entry");
            write_stderr(b"hidden-queued|");
            crate::exit_restore::restore_terminal();
            write_stderr(b"visible-exit-restore|");

            enter().expect("re-enter alternate screen");
            write_stderr(b"hidden-reenter|");
            crate::exit_restore::terminal_release_tail(&mut out);
            write_stderr(b"visible-release-tail|");
            leave().expect("leave after release tail");
            return;
        }

        let pty = nix::pty::openpty(None, None).expect("open test pty");
        let mut master = std::fs::File::from(pty.master);
        let (output_tx, output_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                match master.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => output.extend_from_slice(&chunk[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = output_tx.send(output);
        });
        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", TEST_PATH, "--nocapture"])
            .env(CHILD_ENV, "1")
            .stdin(slave_stdio(&pty.slave))
            .stdout(slave_stdio(&pty.slave))
            .stderr(slave_stdio(&pty.slave))
            .spawn()
            .expect("spawn mounted TUI child");
        drop(pty.slave);
        let Ok(output) = output_rx.recv_timeout(std::time::Duration::from_secs(3)) else {
            let _ = child.kill();
            let _ = output_rx.recv_timeout(std::time::Duration::from_secs(3));
            let _ = child.wait();
            let _ = reader.join();
            panic!("mounted TUI child did not exit");
        };
        reader.join().expect("PTY reader finishes");
        let status = child.wait().expect("wait for mounted TUI child");
        assert!(status.success(), "mounted TUI child failed: {status}");
        let output = String::from_utf8_lossy(&output);
        for hidden in ["hidden-enter|", "hidden-queued|", "hidden-reenter|"] {
            assert!(
                !output.contains(hidden),
                "mounted stderr leaked {hidden:?}: {output}"
            );
        }
        let visible = [
            "visible-leave|",
            "visible-exit-restore|",
            "visible-release-tail|",
        ];
        let mut cursor = 0;
        for marker in visible {
            let index = output[cursor..]
                .find(marker)
                .unwrap_or_else(|| panic!("restored stderr omitted {marker:?}: {output}"));
            cursor += index + marker.len();
        }

        let pty = nix::pty::openpty(None, None).expect("open redirected-stderr pty");
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", TEST_PATH, "--nocapture"])
            .env(REDIRECTED_ENV, "1")
            .stdin(slave_stdio(&pty.slave))
            .stdout(slave_stdio(&pty.slave))
            .stderr(Stdio::piped())
            .output()
            .expect("run with redirected stderr");
        assert!(output.status.success(), "redirected-stderr child failed");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("redirected-stderr-visible|"),
            "stdout TTY plus redirected stderr preserves fd 2"
        );
    }
}
