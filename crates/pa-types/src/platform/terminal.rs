#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtyCooked {
    AlreadyCooked,
    Repaired,
    Unavailable,
}

#[cfg(unix)]
fn cooked(attrs: &libc::termios) -> bool {
    attrs.c_lflag & (libc::ICANON | libc::ECHO) == (libc::ICANON | libc::ECHO)
}

#[cfg(target_os = "linux")]
const OLCUC: libc::tcflag_t = libc::OLCUC;
#[cfg(all(unix, not(target_os = "linux")))]
const OLCUC: libc::tcflag_t = 0;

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

#[cfg(all(unix, target_os = "linux"))]
const STDIN_TTY_PATH: &str = "/proc/self/fd/0";
#[cfg(all(unix, not(target_os = "linux")))]
const STDIN_TTY_PATH: &str = "/dev/fd/0";

#[cfg(unix)]
fn tty() -> Option<File> {
    match File::open("/dev/tty") {
        Ok(tty) => Some(tty),
        Err(_) => File::open(STDIN_TTY_PATH).ok(),
    }
}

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

#[cfg(not(unix))]
pub fn restart_output() {}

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
mod tests {
    use super::*;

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

    #[test]
    fn cooked_requires_icanon_and_echo() {
        assert!(!cooked(&attrs_with(0)));
        assert!(!cooked(&attrs_with(libc::ICANON)));
        assert!(!cooked(&attrs_with(libc::ECHO)));
        assert!(cooked(&attrs_with(libc::ICANON | libc::ECHO)));
    }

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
