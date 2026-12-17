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

use base64::Engine as _;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockedKind {
    Permission,
    Question,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Working,
    Idle,
    Done,
    Error,
    Blocked(BlockedKind),
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Idle => "idle",
            Self::Done => "done",
            Self::Error => "error",
            Self::Blocked(_) => "blocked",
        }
    }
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
    written: Option<Status>,
}

impl Reporter {
    fn owed(&self) -> Option<Status> {
        let Support::Supported { states, .. } = &self.support else {
            return None;
        };
        [self.current?, Status::Idle]
            .into_iter()
            .find(|status| states.iter().any(|state| state == status.word()))
            .filter(|status| Some(*status) != self.written)
    }

    fn payload(&self, status: Status) -> String {
        let mut body = format!("\x1b]7501;state={}:app={APP}", status.word());
        if let (Status::Blocked(kind), Support::Supported { kinds, .. }) = (status, &self.support) {
            // Notifications can leave the terminal. Never include prompt text, URLs or credentials.
            let (kind, message) = match kind {
                BlockedKind::Auth => ("auth", "Sign in required"),
                BlockedKind::Permission => ("permission", "Confirmation required"),
                BlockedKind::Question => ("question", "Waiting for your choice"),
            };
            if kinds.iter().any(|accepted| accepted == kind) {
                let _ = write!(body, ":kind={kind}");
            }
            let encoded = base64::engine::general_purpose::STANDARD.encode(message);
            let _ = write!(body, ":msg={encoded}");
        }
        body.push_str("\x1b\\");
        body
    }

    fn flush(&mut self) {
        let Some(status) = self.owed() else {
            return;
        };
        let mut out = std::io::stdout();
        if out
            .write_all(self.payload(status).as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.written = Some(status);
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

    #[test]
    fn only_supported_changes_are_reported() {
        assert_eq!(reporter(Support::Pending, Status::Working).owed(), None);
        assert_eq!(reporter(Support::Unsupported, Status::Working).owed(), None);
        let mut r = reporter(supported(&BASE_STATES, &BASE_KINDS), Status::Working);
        assert_eq!(r.owed(), Some(Status::Working));
        r.written = r.owed();
        assert_eq!(r.owed(), None);
        for kind in [
            BlockedKind::Auth,
            BlockedKind::Question,
            BlockedKind::Permission,
        ] {
            r.current = Some(Status::Blocked(kind));
            assert_eq!(r.owed(), r.current);
            r.written = r.owed();
            assert_eq!(r.owed(), None);
        }
    }

    #[test]
    fn blocked_respects_advertised_states_and_kinds() {
        let blocked = Status::Blocked(BlockedKind::Auth);
        let mut r = reporter(supported(&BASE_STATES, &BASE_KINDS), blocked);
        assert_eq!(
            r.payload(blocked),
            "\x1b]7501;state=blocked:app=prime-agent:kind=auth:msg=U2lnbiBpbiByZXF1aXJlZA==\x1b\\"
        );
        r.support = supported(&BASE_STATES, &["question"]);
        assert_eq!(
            r.payload(blocked),
            "\x1b]7501;state=blocked:app=prime-agent:msg=U2lnbiBpbiByZXF1aXJlZA==\x1b\\"
        );
        r.support = supported(&["working", "idle"], &[]);
        assert_eq!(r.owed(), Some(Status::Idle));
        r.support = supported(&["working"], &[]);
        assert_eq!(r.owed(), None);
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
