//! OSC 7577 (Program Resume Protocol) reports: lets supporting terminals
//! automatically restore `prime-agent` sessions across restarts and reboots.
//! <https://www.superlogical.com/rex/docs/build/program-resume>
//!
//! Active only when `OSC7577_TOKEN` is set and non-empty and stdout is a
//! terminal. Intentional user exits emit `clear=1`; view handoffs and
//! crashes do not, so sudden terminal restarts resume the active surface.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use sha2::{Digest, Sha256};

const TOKEN_ENV: &str = "OSC7577_TOKEN";
const PROGRAM_NAME: &str = "prime-agent";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Report {
    Resume {
        argv: Vec<String>,
        cwd: Option<String>,
    },
    Clear,
}

#[derive(Default)]
struct Reporter {
    last: Option<Report>,
}

impl Reporter {
    fn matches_resume(&self, argv: &[&str], cwd: Option<&str>) -> bool {
        matches!(
            &self.last,
            Some(Report::Resume {
                argv: prev_argv,
                cwd: prev_cwd,
            }) if prev_argv.len() == argv.len()
                && prev_argv.iter().zip(argv).all(|(a, b)| a == b)
                && prev_cwd.as_deref() == cwd
        )
    }

    fn emit(
        &mut self,
        report: Report,
        token: Option<&str>,
        pid: u32,
        unix_secs: u64,
        out: &mut dyn Write,
    ) {
        let Some(token) = token.filter(|token| !token.is_empty()) else {
            return;
        };
        if self.last.as_ref() == Some(&report) {
            return;
        }
        let sequence = format_sequence(&report, token, pid, unix_secs);
        if out
            .write_all(sequence.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.last = Some(report);
        }
    }

    fn emit_clear(&mut self, token: Option<&str>, pid: u32, unix_secs: u64, out: &mut dyn Write) {
        let Some(token) = token.filter(|token| !token.is_empty()) else {
            return;
        };
        let sequence = format_sequence(&Report::Clear, token, pid, unix_secs);
        if out
            .write_all(sequence.as_bytes())
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.last = Some(Report::Clear);
        }
    }
}

static REPORTER: std::sync::Mutex<Reporter> = std::sync::Mutex::new(Reporter { last: None });

fn reporter() -> std::sync::MutexGuard<'static, Reporter> {
    REPORTER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_token() -> Option<String> {
    parse_token(std::env::var(TOKEN_ENV).ok())
}

fn parse_token(raw: Option<String>) -> Option<String> {
    raw.filter(|token| !token.is_empty())
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |duration| duration.as_secs().max(1))
}

fn has_control_chars(value: &str) -> bool {
    value.chars().any(|ch| {
        matches!(
            ch,
            '\u{0000}'..='\u{001F}' | '\u{007F}' | '\u{0080}'..='\u{009F}'
        )
    })
}

fn valid_arg0(arg0: &str) -> bool {
    !arg0.is_empty()
        && !has_control_chars(arg0)
        && (Path::new(arg0).is_absolute() || !arg0.contains(['/', '\\']))
}

fn valid_argv(argv: &[&str]) -> bool {
    !argv.is_empty() && valid_arg0(argv[0]) && argv[1..].iter().all(|arg| !has_control_chars(arg))
}

fn valid_abs_cwd(cwd: &Path) -> Option<&str> {
    let text = cwd.to_str()?;
    if text.is_empty() || !cwd.is_absolute() || has_control_chars(text) {
        return None;
    }
    Some(text)
}

fn build_resume_report(argv: &[&str], cwd: &Path) -> Report {
    if !valid_argv(argv) {
        return Report::Clear;
    }
    Report::Resume {
        argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
        cwd: valid_abs_cwd(cwd).map(str::to_string),
    }
}

fn encode_b64(value: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
}

fn compute_mac(body_before_colon_mac: &str, token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body_before_colon_mac.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn format_sequence(report: &Report, token: &str, pid: u32, unix_secs: u64) -> String {
    let prefix = match report {
        Report::Resume { argv, cwd } => {
            let encoded_argv = argv
                .iter()
                .map(|arg| encode_b64(arg))
                .collect::<Vec<_>>()
                .join(",");
            let mut body = format!("pid={pid}:time={unix_secs}:argv={encoded_argv}");
            if let Some(abs_cwd) = cwd.as_deref() {
                let encoded_cwd = encode_b64(abs_cwd);
                let _ = write!(body, ":cwd={encoded_cwd}");
            }
            body
        }
        Report::Clear => format!("pid={pid}:time={unix_secs}:clear=1"),
    };
    let mac = compute_mac(&prefix, token);
    format!("\x1b]7577;{prefix}:mac={mac}\x1b\\")
}

/// Report the active chat session (`prime-agent --resume <session_id>`), or
/// emit `clear=1` for ephemeral `--no-session` sessions.
pub(crate) fn report_session(session_id: &str, cwd: &Path, persisted: bool) {
    let Some(token) = read_token() else {
        return;
    };
    let mut out = std::io::stdout();
    if !out.is_terminal() {
        return;
    }
    let mut guard = reporter();
    if !persisted || session_id.is_empty() {
        guard.emit(
            Report::Clear,
            Some(&token),
            std::process::id(),
            unix_secs(),
            &mut out,
        );
        return;
    }
    let argv = [PROGRAM_NAME, "--resume", session_id];
    let abs_cwd = valid_abs_cwd(cwd);
    if valid_argv(&argv) && guard.matches_resume(&argv, abs_cwd) {
        return;
    }
    let report = build_resume_report(&argv, cwd);
    guard.emit(
        report,
        Some(&token),
        std::process::id(),
        unix_secs(),
        &mut out,
    );
}

/// Report the agents view (`prime-agent --resume`).
pub(crate) fn report_agents_view(cwd: &Path) {
    let Some(token) = read_token() else {
        return;
    };
    let mut out = std::io::stdout();
    if !out.is_terminal() {
        return;
    }
    let mut guard = reporter();
    let argv = [PROGRAM_NAME, "--resume"];
    let abs_cwd = valid_abs_cwd(cwd);
    if guard.matches_resume(&argv, abs_cwd) {
        return;
    }
    let report = build_resume_report(&argv, cwd);
    guard.emit(
        report,
        Some(&token),
        std::process::id(),
        unix_secs(),
        &mut out,
    );
}

/// Clear any terminal resume record on an intentional clean user exit.
pub(crate) fn clear() {
    let Some(token) = read_token() else {
        return;
    };
    let mut out = std::io::stdout();
    if !out.is_terminal() {
        return;
    }
    reporter().emit_clear(Some(&token), std::process::id(), unix_secs(), &mut out);
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TOKEN: &str = "dummy-token-replace-me";
    const TEST_PID: u32 = 74_877;
    const TEST_TIME: u64 = 1_795_543_200;

    fn unwrap_osc7577(bytes: &[u8]) -> &str {
        let text = std::str::from_utf8(bytes).expect("utf-8 osc");
        assert!(text.starts_with("\x1b]7577;"), "prefix: {text}");
        assert!(text.ends_with("\x1b\\"), "ST suffix: {text}");
        &text[7..text.len() - 2]
    }

    #[test]
    fn mac_matches_published_spec_test_vector() {
        let mac = compute_mac("pid=74877:time=1795543200:clear=1", TEST_TOKEN);
        assert_eq!(
            mac,
            "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93"
        );
        let seq = format_sequence(&Report::Clear, TEST_TOKEN, TEST_PID, TEST_TIME);
        assert_eq!(
            seq,
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn formats_resume_report_with_base64_argv_cwd_and_trailing_mac() {
        let mut reporter = Reporter::default();
        let mut out = Vec::new();
        let report = build_resume_report(
            &[PROGRAM_NAME, "--resume", "sess-123"],
            Path::new("/work/project"),
        );
        reporter.emit(report, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        let body = unwrap_osc7577(&out);
        let expected_argv = format!(
            "{},{},{}",
            encode_b64("prime-agent"),
            encode_b64("--resume"),
            encode_b64("sess-123")
        );
        let expected_cwd = encode_b64("/work/project");
        let expected_prefix =
            format!("pid={TEST_PID}:time={TEST_TIME}:argv={expected_argv}:cwd={expected_cwd}");
        let expected_mac = compute_mac(&expected_prefix, TEST_TOKEN);
        assert_eq!(body, format!("{expected_prefix}:mac={expected_mac}"));
        assert!(body.rsplit(':').next().unwrap().starts_with("mac="));
        assert_eq!(expected_mac.len(), 64);
    }

    #[test]
    fn omits_relative_or_control_char_cwd() {
        let mut reporter = Reporter::default();
        let mut out = Vec::new();
        let rel = build_resume_report(
            &[PROGRAM_NAME, "--resume", "sess-1"],
            Path::new("relative/dir"),
        );
        reporter.emit(rel, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        let body = unwrap_osc7577(&out);
        assert!(
            !body.contains(":cwd="),
            "relative cwd must be omitted: {body}"
        );
        assert!(body.contains(":argv="));

        let mut ctrl_out = Vec::new();
        let ctrl = build_resume_report(
            &[PROGRAM_NAME, "--resume", "sess-2"],
            Path::new("/tmp/bad\ncwd"),
        );
        reporter.emit(ctrl, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut ctrl_out);
        let ctrl_body = unwrap_osc7577(&ctrl_out);
        assert!(
            !ctrl_body.contains(":cwd="),
            "control-char cwd must be omitted: {ctrl_body}"
        );
    }

    #[test]
    fn rejects_control_chars_in_argv_and_falls_back_to_clear() {
        for bad in ["bad\0id", "bad\nid", "bad\x7fid", "bad\u{0085}id"] {
            let report = build_resume_report(&[PROGRAM_NAME, "--resume", bad], Path::new("/tmp"));
            assert_eq!(
                report,
                Report::Clear,
                "must reject control chars in {bad:?}"
            );
        }
        let rel_arg0 = build_resume_report(&["./prime-agent", "--resume"], Path::new("/tmp"));
        assert_eq!(rel_arg0, Report::Clear);

        let mut reporter = Reporter::default();
        let mut out = Vec::new();
        let report = build_resume_report(&[PROGRAM_NAME, "--resume", "a\x1bb"], Path::new("/tmp"));
        reporter.emit(report, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        let body = unwrap_osc7577(&out);
        assert!(
            body.contains(":clear=1:mac="),
            "expected clear fallback: {body}"
        );
        assert!(!body.contains(":argv="));
    }

    #[test]
    fn noop_when_token_absent_or_empty() {
        assert_eq!(parse_token(None), None);
        assert_eq!(parse_token(Some(String::new())), None);
        assert_eq!(
            parse_token(Some("tok".to_string())),
            Some("tok".to_string())
        );

        let mut reporter = Reporter::default();
        let mut out = Vec::new();
        let report = build_resume_report(&[PROGRAM_NAME, "--resume", "s1"], Path::new("/tmp"));
        reporter.emit(report.clone(), None, TEST_PID, TEST_TIME, &mut out);
        reporter.emit(report.clone(), Some(""), TEST_PID, TEST_TIME, &mut out);
        reporter.emit_clear(None, TEST_PID, TEST_TIME, &mut out);
        reporter.emit_clear(Some(""), TEST_PID, TEST_TIME, &mut out);
        assert!(out.is_empty());

        // Absent/empty token must not poison dedup state once a token is present.
        reporter.emit(report, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(!out.is_empty());
    }

    #[test]
    fn deduplicates_identical_reports_reemits_on_switch_and_clears() {
        let mut reporter = Reporter::default();
        let mut out = Vec::new();

        let s1 = build_resume_report(&[PROGRAM_NAME, "--resume", "s1"], Path::new("/w/a"));
        reporter.emit(s1.clone(), Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(!out.is_empty());
        out.clear();

        // Steady frame: identical (argv, cwd) writes nothing.
        reporter.emit(s1, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(out.is_empty());

        // Switching to agents view re-emits.
        let agents = build_resume_report(&[PROGRAM_NAME, "--resume"], Path::new("/w/a"));
        reporter.emit(
            agents.clone(),
            Some(TEST_TOKEN),
            TEST_PID,
            TEST_TIME,
            &mut out,
        );
        assert!(!out.is_empty());
        out.clear();

        // Steady frame in agents view writes nothing.
        reporter.emit(agents, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(out.is_empty());

        // Switching to another session re-emits.
        let s2 = build_resume_report(&[PROGRAM_NAME, "--resume", "s2"], Path::new("/w/b"));
        reporter.emit(s2, Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(!out.is_empty());
        out.clear();

        // Ephemeral --no-session emits clear=1 once and dedups repeats.
        reporter.emit(
            Report::Clear,
            Some(TEST_TOKEN),
            TEST_PID,
            TEST_TIME,
            &mut out,
        );
        assert!(unwrap_osc7577(&out).contains(":clear=1:mac="));
        out.clear();
        reporter.emit(
            Report::Clear,
            Some(TEST_TOKEN),
            TEST_PID,
            TEST_TIME,
            &mut out,
        );
        assert!(out.is_empty());

        // Explicit exit clear emits clear=1.
        reporter.emit_clear(Some(TEST_TOKEN), TEST_PID, TEST_TIME, &mut out);
        assert!(unwrap_osc7577(&out).contains(":clear=1:mac="));
    }
}
