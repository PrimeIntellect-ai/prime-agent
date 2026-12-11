//! OSC 7501 (Program Status Protocol) reports: the terminal's record of
//! what this program is doing.
//! <https://www.superlogical.com/rex/docs/build/program-status>
//!
//! Reports are written only once the terminal answered the protocol's
//! feature detection (the query rides the terminal probe, see
//! `enhanced_keys`); until then, and on terminals that did not answer,
//! nothing is written. The program never clears its record: on exit the
//! terminal drops `working` itself and keeps `done`/`error` for the user
//! (the protocol's "Lifetime").

use std::fmt::Write as _;
use std::io::Write as _;

/// The app key every report repeats (each report replaces its record).
const APP: &str = "prime-agent";

/// The states a detection reply without `states=` accepts (fixed by the
/// protocol's "Feature detection").
const BASE_STATES: [&str; 5] = ["idle", "working", "done", "blocked", "error"];

/// The blocked kinds a detection reply without `kinds=` accepts (fixed by the
/// protocol's "Feature detection").
const BASE_KINDS: [&str; 3] = ["permission", "question", "auth"];

/// Bounded UTF-8 cap on the optional `msg` before base64 encoding, keeping the
/// whole OSC 7501 sequence well under the protocol's 2048-byte maximum.
const MAX_MSG_BYTES: usize = 160;

/// Why the TUI is blocked waiting on user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockedKind {
    Permission,
    /// OSC 7501 protocol kind reserved for interactive question prompts.
    #[cfg_attr(not(test), allow(dead_code))]
    Question,
    Auth,
}

impl BlockedKind {
    fn word(self) -> &'static str {
        match self {
            BlockedKind::Permission => "permission",
            BlockedKind::Question => "question",
            BlockedKind::Auth => "auth",
        }
    }
}

/// The statuses the TUI reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Working,
    Idle,
    Done,
    Error,
    Blocked {
        kind: BlockedKind,
        msg: Option<String>,
    },
}

impl Status {
    pub(crate) fn blocked(kind: BlockedKind, msg: impl Into<String>) -> Self {
        Status::Blocked {
            kind,
            msg: Some(msg.into()),
        }
    }

    fn word(&self) -> &'static str {
        match self {
            Status::Working => "working",
            Status::Idle => "idle",
            Status::Done => "done",
            Status::Error => "error",
            Status::Blocked { .. } => "blocked",
        }
    }
}

/// Normalize a blocked reason to a single sanitized UTF-8 line within [`MAX_MSG_BYTES`].
fn sanitize_msg(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    if out.len() > MAX_MSG_BYTES {
        let mut cut = MAX_MSG_BYTES;
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        while out.ends_with(' ') {
            out.pop();
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The terminal's answer to the feature detection.
#[derive(Debug)]
enum Support {
    Pending,
    Unsupported,
    /// The states and blocked kinds the terminal accepts.
    Supported {
        states: Vec<String>,
        kinds: Vec<String>,
    },
}

#[derive(Debug)]
struct Reporter {
    support: Support,
    /// The status the surface currently reports.
    current: Option<Status>,
    /// The full OSC 7501 sequence the terminal last received.
    written: Option<String>,
}

impl Reporter {
    /// The full OSC 7501 report for the current status: falls back to `idle`
    /// when the terminal does not accept the desired state, or `None` when no
    /// accepted state applies.
    fn payload(&self) -> Option<String> {
        let Support::Supported { states, kinds } = &self.support else {
            return None;
        };
        let current = self.current.as_ref()?;
        let accepted_state = |word: &str| states.iter().any(|state| state == word);
        let (word, blocked) = match current {
            Status::Blocked { kind, msg } if accepted_state("blocked") => {
                ("blocked", Some((*kind, msg.as_deref())))
            }
            Status::Blocked { .. } => {
                if accepted_state(Status::Idle.word()) {
                    (Status::Idle.word(), None)
                } else {
                    return None;
                }
            }
            other => {
                let desired = other.word();
                if accepted_state(desired) {
                    (desired, None)
                } else if accepted_state(Status::Idle.word()) {
                    (Status::Idle.word(), None)
                } else {
                    return None;
                }
            }
        };

        let mut payload = format!("\x1b]7501;state={word}:app={APP}");
        if let Some((kind, msg)) = blocked {
            let kind_word = kind.word();
            if kinds.iter().any(|accepted| accepted == kind_word) {
                let _ = write!(payload, ":kind={kind_word}");
            }
            if let Some(sanitized) = msg.and_then(sanitize_msg) {
                use base64::Engine;
                let encoded = base64::engine::general_purpose::STANDARD.encode(sanitized);
                let _ = write!(payload, ":msg={encoded}");
            }
        }
        payload.push_str("\x1b\\");
        Some(payload)
    }

    /// The report owed to the terminal, unless the terminal already has the
    /// exact same payload.
    fn owed(&self) -> Option<String> {
        let payload = self.payload()?;
        (self.written.as_deref() != Some(payload.as_str())).then_some(payload)
    }

    fn flush(&mut self) {
        let Some(payload) = self.owed() else {
            return;
        };
        let mut out = std::io::stdout();
        if out
            .write_all(payload.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.written = Some(payload);
        }
    }
}

static REPORTER: std::sync::Mutex<Reporter> = std::sync::Mutex::new(Reporter {
    support: Support::Pending,
    current: None,
    written: None,
});

fn reporter() -> std::sync::MutexGuard<'static, Reporter> {
    REPORTER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Report the surface's status.
pub(crate) fn report(status: Status) {
    let mut reporter = reporter();
    reporter.current = Some(status);
    reporter.flush();
}

/// Record the feature detection's outcome (`None`: unsupported) and send
/// the current status to a supporting terminal.
pub(crate) fn detected(reply: Option<crossterm::terminal::ProgramStatusSupport>) {
    let mut reporter = reporter();
    reporter.support = match reply {
        Some(reply) => Support::Supported {
            states: reply
                .states
                .unwrap_or_else(|| BASE_STATES.map(str::to_string).to_vec()),
            kinds: reply
                .kinds
                .unwrap_or_else(|| BASE_KINDS.map(str::to_string).to_vec()),
        },
        None => Support::Unsupported,
    };
    reporter.flush();
}

/// Stand the reports down for the process exit: a detection answer that
/// lands during the exit restore records its support but writes nothing,
/// so on exit the terminal keeps the record it has.
pub(crate) fn release_for_exit() {
    reporter().current = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn reporter(support: Support, current: Status) -> Reporter {
        Reporter {
            support,
            current: Some(current),
            written: None,
        }
    }

    fn supported(states: &[&str], kinds: &[&str]) -> Support {
        Support::Supported {
            states: states.iter().map(ToString::to_string).collect(),
            kinds: kinds.iter().map(ToString::to_string).collect(),
        }
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    #[test]
    fn only_a_supporting_terminal_is_owed_a_report() {
        assert_eq!(reporter(Support::Pending, Status::Working).owed(), None);
        assert_eq!(reporter(Support::Unsupported, Status::Working).owed(), None);
        let mut supporting = reporter(supported(&BASE_STATES, &BASE_KINDS), Status::Working);
        let expected = "\x1b]7501;state=working:app=prime-agent\x1b\\".to_string();
        assert_eq!(supporting.owed().as_deref(), Some(expected.as_str()));
        supporting.written = Some(expected);
        assert_eq!(supporting.owed(), None, "an unchanged status is not resent");
    }

    #[test]
    fn an_unaccepted_state_falls_back_to_idle_or_nothing() {
        let without_done = supported(&["idle", "working", "blocked", "error"], &BASE_KINDS);
        assert_eq!(
            reporter(without_done, Status::Done).owed().as_deref(),
            Some("\x1b]7501;state=idle:app=prime-agent\x1b\\")
        );
        assert_eq!(
            reporter(supported(&["working"], &BASE_KINDS), Status::Done).owed(),
            None
        );
    }

    #[test]
    fn blocked_reports_kind_and_base64_msg_for_all_kinds() {
        for (kind, word, message) in [
            (BlockedKind::Auth, "auth", "Sign in required"),
            (BlockedKind::Permission, "permission", "Update Prime Agent"),
            (BlockedKind::Question, "question", "Choose account"),
        ] {
            let r = reporter(
                supported(&BASE_STATES, &BASE_KINDS),
                Status::blocked(kind, message),
            );
            let expected = format!(
                "\x1b]7501;state=blocked:app=prime-agent:kind={word}:msg={}\x1b\\",
                b64(message)
            );
            assert_eq!(r.owed().as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn blocked_msg_sanitizes_control_chars_and_truncates_utf8_cleanly() {
        let dirty = "\x00Sign\nin\r\t\x1b[31mrequired\x7f\u{0085}\u{009b}now  ";
        let r = reporter(
            supported(&BASE_STATES, &BASE_KINDS),
            Status::blocked(BlockedKind::Auth, dirty),
        );
        let expected_msg = "Sign in [31mrequired now";
        let expected = format!(
            "\x1b]7501;state=blocked:app=prime-agent:kind=auth:msg={}\x1b\\",
            b64(expected_msg)
        );
        assert_eq!(r.owed().as_deref(), Some(expected.as_str()));

        let blank = reporter(
            supported(&BASE_STATES, &BASE_KINDS),
            Status::blocked(BlockedKind::Question, "\x00\n\x7f\u{0090}  "),
        );
        assert_eq!(
            blank.owed().as_deref(),
            Some("\x1b]7501;state=blocked:app=prime-agent:kind=question\x1b\\")
        );

        // Multi-byte UTF-8 boundary: 53 * 3-byte char = 159 bytes; 54th char pushes past 160.
        let long = "あ".repeat(60);
        let r_long = reporter(
            supported(&BASE_STATES, &BASE_KINDS),
            Status::blocked(BlockedKind::Permission, long),
        );
        let expected_long = "あ".repeat(53);
        let expected = format!(
            "\x1b]7501;state=blocked:app=prime-agent:kind=permission:msg={}\x1b\\",
            b64(&expected_long)
        );
        assert_eq!(r_long.owed().as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn blocked_falls_back_to_idle_when_states_exclude_blocked() {
        let r = reporter(
            supported(&["idle", "working", "done", "error"], &BASE_KINDS),
            Status::blocked(BlockedKind::Auth, "Sign in required"),
        );
        assert_eq!(
            r.owed().as_deref(),
            Some("\x1b]7501;state=idle:app=prime-agent\x1b\\")
        );
    }

    #[test]
    fn blocked_omits_kind_when_kinds_exclude_it() {
        let r = reporter(
            supported(&BASE_STATES, &["permission"]),
            Status::blocked(BlockedKind::Auth, "Sign in required"),
        );
        let expected = format!(
            "\x1b]7501;state=blocked:app=prime-agent:msg={}\x1b\\",
            b64("Sign in required")
        );
        assert_eq!(r.owed().as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn detected_defaults_kinds_to_base_kinds_when_omitted() {
        let _lock = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *super::reporter() = Reporter {
            support: Support::Pending,
            current: Some(Status::blocked(BlockedKind::Auth, "Sign in required")),
            written: None,
        };
        detected(Some(crossterm::terminal::ProgramStatusSupport {
            states: None,
            kinds: None,
        }));
        let expected = format!(
            "\x1b]7501;state=blocked:app=prime-agent:kind=auth:msg={}\x1b\\",
            b64("Sign in required")
        );
        assert_eq!(
            super::reporter().written.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn blocked_deduplicates_identical_reports_and_reemits_on_kind_or_msg_change() {
        let mut r = reporter(
            supported(&BASE_STATES, &BASE_KINDS),
            Status::blocked(BlockedKind::Auth, "Sign in required"),
        );
        let first = r.owed().expect("initial payload");
        r.written = Some(first);
        assert_eq!(r.owed(), None, "identical report is deduplicated");

        r.current = Some(Status::blocked(BlockedKind::Auth, "Sign\nin\trequired"));
        assert_eq!(
            r.owed(),
            None,
            "equivalent post-sanitization report is deduplicated"
        );

        r.current = Some(Status::blocked(BlockedKind::Auth, "Login to Anthropic"));
        let second = r.owed().expect("changed msg re-emits");
        r.written = Some(second);

        r.current = Some(Status::blocked(
            BlockedKind::Permission,
            "Login to Anthropic",
        ));
        let third = r.owed().expect("changed kind re-emits");
        assert!(third.contains(":kind=permission:"));
    }

    #[test]
    fn a_detection_answer_after_the_exit_release_writes_nothing() {
        let _lock = crate::enhanced_keys::TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *super::reporter() = Reporter {
            support: Support::Pending,
            current: None,
            written: None,
        };
        report(Status::Working);
        crate::enhanced_keys::release_for_exit();
        detected(Some(crossterm::terminal::ProgramStatusSupport {
            states: None,
            kinds: None,
        }));
        assert_eq!(super::reporter().written, None);
    }
}
