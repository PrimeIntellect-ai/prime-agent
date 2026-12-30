//! Inline terminal image protocol detection: the single source of
//! truth that pa-cli/pa-tui/pa-daemon/pa-core all read so the detector
//! lives in one place and the TUI can forward its resolved protocol
//! to the daemon's session worker on create.

/// Which inline image graphics protocol the current terminal supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageProtocol {
    /// Kitty Graphics Protocol (`\x1b_G...`); PNG only.
    Kitty,
    /// iTerm2 inline-image escape (`\x1b]1337;File=...`); PNG / JPEG / GIF / WebP.
    ITerm2,
    /// No inline graphics; the metadata placeholder renders instead.
    None,
}

impl ImageProtocol {
    /// The wire-level string shape used for `PA_CLIENT_IMAGE_PROTOCOL`
    /// and the `PA_IMAGE_PROTOCOL` env override.
    #[must_use]
    pub fn as_env_value(self) -> &'static str {
        match self {
            ImageProtocol::Kitty => "kitty",
            ImageProtocol::ITerm2 => "iterm2",
            ImageProtocol::None => "none",
        }
    }
}

/// Detect the inline image protocol the host terminal supports. The
/// `PA_IMAGE_PROTOCOL` env override (`kitty`/`iterm2`/`off`/`none`)
/// wins for debugging and tests; otherwise the standard env markers
/// for each supported terminal pick the protocol.
#[must_use]
pub fn detect_image_protocol() -> ImageProtocol {
    detect_image_protocol_from_env(|key| std::env::var(key).ok())
}

/// Testable variant of [`detect_image_protocol`] that reads from a
/// caller-supplied env source. Follows the documented precedence:
/// `PA_IMAGE_PROTOCOL` first, then `TMUX`/`STY` -> `None`, then
/// `KITTY_WINDOW_ID`/`GHOSTTY_RESOURCES_DIR` -> `Kitty`, then
/// `TERM_PROGRAM` (`kitty`/`ghostty`/`wezterm`/`rex` -> `Kitty`;
/// `iterm.app` -> `ITerm2`), then `ITERM_SESSION_ID` -> `ITerm2`,
/// else `None`.
#[must_use]
pub fn detect_image_protocol_from_env(read: impl Fn(&str) -> Option<String>) -> ImageProtocol {
    if let Some(value) = read("PA_IMAGE_PROTOCOL") {
        return match value.trim().to_ascii_lowercase().as_str() {
            "kitty" => ImageProtocol::Kitty,
            "iterm2" | "iterm" => ImageProtocol::ITerm2,
            _ => ImageProtocol::None,
        };
    }
    // Inside tmux or GNU screen, inherited outer TERM_PROGRAM / KITTY_WINDOW_ID
    // vars would emit raw graphics escapes without multiplexer passthrough.
    if read("TMUX").is_some() || read("STY").is_some() {
        return ImageProtocol::None;
    }
    if read("KITTY_WINDOW_ID").is_some() || read("GHOSTTY_RESOURCES_DIR").is_some() {
        return ImageProtocol::Kitty;
    }
    let term_program = read("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match term_program.as_str() {
        "kitty" | "ghostty" | "wezterm" | "rex" => return ImageProtocol::Kitty,
        "iterm.app" => return ImageProtocol::ITerm2,
        _ => {}
    }
    if read("ITERM_SESSION_ID").is_some() {
        return ImageProtocol::ITerm2;
    }
    ImageProtocol::None
}

/// Open `path` read-only without blocking on special files (`O_NONBLOCK` on
/// Unix) so a FIFO swapped in at an image path can never park the TUI draw
/// thread before `metadata().is_file()` rejects it.
///
/// # Errors
///
/// Propagates any `std::io::Error` from opening `path`.
#[cfg(unix)]
pub fn open_nonblocking_readonly(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// Open `path` read-only on non-Unix platforms.
///
/// # Errors
///
/// Propagates any `std::io::Error` from opening `path`.
#[cfg(not(unix))]
pub fn open_nonblocking_readonly(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_read<'a>(
        map: &'a HashMap<&'static str, &'static str>,
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| map.get(key).map(|v| (*v).to_string())
    }

    #[test]
    fn env_override_wins() {
        let m: HashMap<&str, &str> = [("PA_IMAGE_PROTOCOL", "kitty")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::Kitty
        );
        let m: HashMap<&str, &str> = [("PA_IMAGE_PROTOCOL", "iterm2")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::ITerm2
        );
        let m: HashMap<&str, &str> = [("PA_IMAGE_PROTOCOL", "off")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::None
        );
        let m: HashMap<&str, &str> = [("PA_IMAGE_PROTOCOL", "none")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::None
        );
    }

    #[test]
    fn tmux_and_screen_block_passthrough() {
        let m: HashMap<&str, &str> = [
            ("TMUX", "/tmp/tmux-1000/default,1,0"),
            ("TERM_PROGRAM", "rex"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::None
        );
        let m: HashMap<&str, &str> = [("STY", "1234.pts-0.host"), ("KITTY_WINDOW_ID", "1")]
            .into_iter()
            .collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::None
        );
    }

    #[test]
    fn kitty_family_wins_over_iterm_env() {
        for key in ["KITTY_WINDOW_ID", "GHOSTTY_RESOURCES_DIR"] {
            let m: HashMap<&str, &str> = [(key, "x"), ("ITERM_SESSION_ID", "w0t0p0")]
                .into_iter()
                .collect();
            assert_eq!(
                detect_image_protocol_from_env(make_read(&m)),
                ImageProtocol::Kitty
            );
        }
    }

    #[test]
    fn term_program_maps_to_protocols() {
        for program in ["kitty", "Ghostty", "WEZTERM", "rex"] {
            let m: HashMap<&str, &str> = [("TERM_PROGRAM", program)].into_iter().collect();
            assert_eq!(
                detect_image_protocol_from_env(make_read(&m)),
                ImageProtocol::Kitty
            );
        }
        let m: HashMap<&str, &str> = [("TERM_PROGRAM", "iTerm.app")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::ITerm2
        );
    }

    #[test]
    fn iterm_session_id_without_term_program_is_iterm2() {
        let m: HashMap<&str, &str> = [("ITERM_SESSION_ID", "w0t0p0")].into_iter().collect();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::ITerm2
        );
    }

    #[test]
    fn empty_env_is_none() {
        let m: HashMap<&str, &str> = HashMap::new();
        assert_eq!(
            detect_image_protocol_from_env(make_read(&m)),
            ImageProtocol::None
        );
    }

    #[test]
    fn env_values_round_trip_through_as_env_value() {
        assert_eq!(ImageProtocol::Kitty.as_env_value(), "kitty");
        assert_eq!(ImageProtocol::ITerm2.as_env_value(), "iterm2");
        assert_eq!(ImageProtocol::None.as_env_value(), "none");
    }
}
