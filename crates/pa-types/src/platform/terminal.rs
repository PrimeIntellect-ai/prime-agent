//! Tty line-discipline verification (the platform wall for the dying-surface restore). crossterm's
//! `disable_raw_mode` restores the termios its *first* `enable_raw_mode` saved and swallows every
//! error, so a forced exit can still leave the tty raw: the saved "original" was itself raw (a
//! killed previous run never restored the tty), or the restore write failed silently.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

/// Owns the saved fd 2 while a terminal surface silences writes to it.
#[cfg(unix)]
pub struct StderrIsolation {
    original: Option<OwnedFd>,
}

#[cfg(unix)]
impl StderrIsolation {
    /// Save fd 2 with close-on-exec and redirect it to `/dev/null`.
    ///
    /// # Errors
    ///
    /// Returns an error when fd 2 cannot be duplicated or redirected.
    pub fn acquire() -> io::Result<Self> {
        let original = duplicate_stderr()?;
        let null = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open("/dev/null")?;
        dup2_retry(null.as_raw_fd(), libc::STDERR_FILENO)?;
        Ok(Self {
            original: Some(original),
        })
    }

    /// Restore fd 2 and close the saved descriptor.
    ///
    /// # Errors
    ///
    /// Returns an error when fd 2 cannot be restored; the saved descriptor remains open for retry.
    pub fn release(&mut self) -> io::Result<()> {
        let Some(original) = self.original.as_ref() else {
            return Ok(());
        };
        dup2_retry(original.as_raw_fd(), libc::STDERR_FILENO)?;
        self.original.take();
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for StderrIsolation {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(unix)]
fn duplicate_stderr() -> io::Result<OwnedFd> {
    loop {
        let fd = unsafe {
            // SAFETY: the command duplicates the process stderr descriptor and sets CLOEXEC atomically.
            libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3)
        };
        if fd >= 0 {
            return Ok(unsafe {
                // SAFETY: successful fcntl returned a newly owned descriptor.
                OwnedFd::from_raw_fd(fd)
            });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn dup2_retry(
    old_fd: std::os::unix::io::RawFd,
    new_fd: std::os::unix::io::RawFd,
) -> io::Result<()> {
    loop {
        let result = unsafe {
            // SAFETY: both descriptors are valid process descriptors owned by this guard or its local file.
            libc::dup2(old_fd, new_fd)
        };
        if result >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// The classic control characters `stty sane` restores (Linux defaults); a poisoned tty may carry
/// zeroes here, and canonical editing depends on them.
#[cfg(unix)]
const SANE_CONTROL_CHARS: [(usize, u8); 12] = [
    (libc::VINTR, 3),
    (libc::VQUIT, 28),
    (libc::VERASE, 127),
    (libc::VKILL, 21),
    (libc::VEOF, 4),
    (libc::VSTART, 17),
    (libc::VSTOP, 19),
    (libc::VSUSP, 26),
    (libc::VREPRINT, 18),
    (libc::VWERASE, 23),
    (libc::VLNEXT, 22),
    (libc::VMIN, 1),
];

/// The outcome of a cooked-tty verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtyCooked {
    /// The tty already reads cooked; nothing changed.
    AlreadyCooked,
    /// The tty read raw and the sane reconstruction was applied.
    Repaired,
    /// No tty or no termios access: nothing to verify (headless harness, dead terminal).
    Unavailable,
}

/// Whether the attrs describe a cooked tty: canonical input and echo -
/// the two flags a raw leak takes away.
#[cfg(unix)]
fn cooked(attrs: &libc::termios) -> bool {
    attrs.c_lflag & (libc::ICANON | libc::ECHO) == (libc::ICANON | libc::ECHO)
}

/// `OLCUC` (map lowercase to uppercase on output) is the one recipe flag
/// only Linux termios carries - macOS never grew the bit.
#[cfg(target_os = "linux")]
const OLCUC: libc::tcflag_t = libc::OLCUC;
/// Other unixes never see the flag; the constant itself stays unix-only.
#[cfg(all(unix, not(target_os = "linux")))]
const OLCUC: libc::tcflag_t = 0;

/// Rebuild a sane cooked mode in place (the `stty sane` recipe): canonical
/// input, echo, signal characters, and classic control characters restored.
#[cfg(unix)]
fn make_sane(attrs: &mut libc::termios) {
    attrs.c_iflag &=
        !(libc::IGNBRK | libc::BRKINT | libc::PARMRK | libc::ISTRIP | libc::INLCR | libc::IGNCR);
    attrs.c_iflag |= libc::ICRNL | libc::IXON;
    attrs.c_oflag &= !(libc::OCRNL | OLCUC | libc::OFILL);
    attrs.c_oflag |= libc::OPOST | libc::ONLCR;
    attrs.c_lflag &= !(libc::ECHONL | libc::ECHOCTL);
    attrs.c_lflag |=
        libc::ISIG | libc::ICANON | libc::ECHO | libc::ECHOE | libc::ECHOK | libc::IEXTEN;
    for (index, value) in SANE_CONTROL_CHARS {
        attrs.c_cc[index] = value;
    }
}

/// The reopen-stdin fallback for the no-controlling-terminal case:
/// Linux exposes open descriptors under /proc, macOS through its
/// fdesc `/dev/fd` (there is no /proc on the Mac).
#[cfg(all(unix, target_os = "linux"))]
const STDIN_TTY_PATH: &str = "/proc/self/fd/0";
#[cfg(all(unix, not(target_os = "linux")))]
const STDIN_TTY_PATH: &str = "/dev/fd/0";

/// The process tty (`/dev/tty`, stdin when no controlling terminal - the
/// restore must still repair the pane it owns).
#[cfg(unix)]
fn tty() -> Option<File> {
    match File::open("/dev/tty") {
        Ok(tty) => Some(tty),
        Err(_) => File::open(STDIN_TTY_PATH).ok(),
    }
}

/// Lift a pending Ctrl+S output stop on the process tty: a stop armed from a VSTOP received while
/// cooked is RUNTIME state - it survives every `tcsetattr`, and the kernel lifts it only on the
/// IXON
/// transition to off (`tcflow(TCOON)` clears only the separate `TCOFF` state). The two-step toggle
/// clears IXON once (lifting the stop), then writes the captured attributes back.
#[cfg(unix)]
pub fn restart_output() {
    let Some(tty) = tty() else {
        return;
    };
    let fd = tty.as_raw_fd();
    let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `tcgetattr` only reads the line discipline into `attrs`.
    if unsafe { libc::tcgetattr(fd, &raw mut attrs) } != 0 {
        return;
    }
    let restored = attrs;
    attrs.c_iflag &= !libc::IXON;
    // SAFETY: the two `tcsetattr` writes run the kernel's one stop-lift
    // (the IXON transition) and then restore the exact captured state.
    unsafe {
        if libc::tcsetattr(fd, libc::TCSANOW, &raw const attrs) == 0 {
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &raw const restored);
        }
    }
}

/// The non-unix arm: no POSIX software flow control to lift.
#[cfg(not(unix))]
pub fn restart_output() {}

/// Verify the process tty and repair a raw state: the force-quit restore
/// already ran its best-effort `disable_raw_mode`, so a raw read here
/// means the saved original was poisoned or the restore write failed.
#[cfg(unix)]
#[must_use]
pub fn ensure_cooked_tty() -> TtyCooked {
    let Some(tty) = tty() else {
        return TtyCooked::Unavailable;
    };
    let fd = tty.as_raw_fd();
    let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `tcgetattr` only reads the line discipline into `attrs`;
    // the fd is the freshly opened process tty.
    if unsafe { libc::tcgetattr(fd, &raw mut attrs) } != 0 {
        return TtyCooked::Unavailable;
    }
    if cooked(&attrs) {
        return TtyCooked::AlreadyCooked;
    }
    make_sane(&mut attrs);
    // SAFETY: `tcsetattr` applies the reconstructed `attrs` to the
    // caller's own tty; the recipe matches the `stty sane` set.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const attrs) } != 0 {
        let _ = io::Write::write_all(
            &mut io::stderr(),
            b"Prime Agent: a raw terminal could not be repaired.\n",
        );
        return TtyCooked::Unavailable;
    }
    TtyCooked::Repaired
}

#[cfg(not(unix))]
#[must_use]
pub fn ensure_cooked_tty() -> TtyCooked {
    TtyCooked::Unavailable
}

#[cfg(all(test, unix))]
mod stderr_isolation_tests {
    use super::StderrIsolation;
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "PA_TYPES_STDERR_ISOLATION_CHILD";
    const TEST_PATH: &str =
        "platform::terminal::stderr_isolation_tests::stderr_isolation_lifecycle";

    fn write_stderr(text: &[u8]) {
        std::io::stderr()
            .lock()
            .write_all(text)
            .expect("write isolated stderr probe");
    }

    #[test]
    fn stderr_isolation_lifecycle() {
        if std::env::var_os(CHILD_ENV).is_some() {
            write_stderr(b"before|");
            let mut isolation = StderrIsolation::acquire().expect("isolate child stderr");
            let saved = isolation
                .original
                .as_ref()
                .expect("saved stderr")
                .as_raw_fd();
            let flags = unsafe {
                // SAFETY: the saved descriptor is owned by the live isolation guard.
                libc::fcntl(saved, libc::F_GETFD)
            };
            assert!(flags >= 0);
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
            write_stderr(b"hidden|");
            isolation.release().expect("release child stderr");
            isolation.release().expect("release is idempotent");
            assert_eq!(
                unsafe {
                    // SAFETY: release closed the saved descriptor; fcntl only checks its state.
                    libc::fcntl(saved, libc::F_GETFD)
                },
                -1
            );
            write_stderr(b"released|");
            {
                let _drop_restores = StderrIsolation::acquire().expect("isolate for drop");
                write_stderr(b"hidden-drop|");
            }
            write_stderr(b"after|");

            let saved = unsafe {
                // SAFETY: this duplicate temporarily preserves stderr while the child tests a closed fd 2.
                libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3)
            };
            assert!(saved >= 0);
            assert_eq!(unsafe { libc::close(libc::STDERR_FILENO) }, 0);
            assert!(StderrIsolation::acquire().is_err());
            assert_eq!(
                unsafe { libc::dup2(saved, libc::STDERR_FILENO) },
                libc::STDERR_FILENO
            );
            assert_eq!(unsafe { libc::close(saved) }, 0);
            write_stderr(b"failed-acquire|");
            return;
        }

        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", TEST_PATH, "--nocapture"])
            .env(CHILD_ENV, "1")
            .stderr(Stdio::piped())
            .output()
            .expect("run stderr guard in isolated child");
        assert!(
            output.status.success(),
            "isolated child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stderr, b"before|released|after|failed-acquire|");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Linux's `termios` alone carries the `c_line` field (macOS omits
    /// it), so the all-zero construction splits by shape.
    #[cfg(target_os = "linux")]
    fn attrs_with(lflag: libc::tcflag_t) -> libc::termios {
        libc::termios {
            c_iflag: 0,
            c_oflag: 0,
            c_cflag: 0,
            c_lflag: lflag,
            c_line: 0,
            c_cc: [0; libc::NCCS],
            c_ispeed: 0,
            c_ospeed: 0,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn attrs_with(lflag: libc::tcflag_t) -> libc::termios {
        libc::termios {
            c_iflag: 0,
            c_oflag: 0,
            c_cflag: 0,
            c_lflag: lflag,
            c_cc: [0; libc::NCCS],
            c_ispeed: 0,
            c_ospeed: 0,
        }
    }

    /// A tty missing either canonical input or echo reads as not cooked.
    #[test]
    fn cooked_requires_icanon_and_echo() {
        assert!(!cooked(&attrs_with(0)));
        assert!(!cooked(&attrs_with(libc::ICANON)));
        assert!(!cooked(&attrs_with(libc::ECHO)));
        assert!(cooked(&attrs_with(libc::ICANON | libc::ECHO)));
    }

    /// The repair rebuilds the `stty sane` mode from any poisoned baseline.
    #[test]
    fn sane_restores_the_line_discipline_and_control_chars() {
        let mut attrs = attrs_with(0);
        attrs.c_iflag = libc::IGNCR | libc::ISTRIP;
        make_sane(&mut attrs);
        assert!(cooked(&attrs));
        assert_eq!(attrs.c_iflag & libc::ICRNL, libc::ICRNL);
        assert_eq!(
            attrs.c_oflag & (libc::OPOST | libc::ONLCR),
            libc::OPOST | libc::ONLCR
        );
        assert_eq!(attrs.c_lflag & libc::ISIG, libc::ISIG);
        assert_eq!(attrs.c_cc[libc::VERASE], 127);
        assert_eq!(attrs.c_cc[libc::VEOF], 4);
        assert_eq!(attrs.c_cc[libc::VMIN], 1);
        // Sane never turns ECHOCTL on (stty sane leaves it off).
        assert_eq!(attrs.c_lflag & libc::ECHOCTL, 0);
    }
}
