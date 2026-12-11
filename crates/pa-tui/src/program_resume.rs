//! [OSC 7577](https://www.superlogical.com/rex/docs/build/program-resume) terminal restart records.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};

static TOKEN: OnceLock<String> = OnceLock::new();

/// Register the terminal's OSC 7577 token once at startup. The CLI removes
/// it from the environment before spawning workers or running tools.
pub fn set_token(token: String) {
    if !token.is_empty() {
        let _ = TOKEN.set(token);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Chat { file: &'a Path, cwd: &'a Path },
    Agents(&'a Path),
    Clear,
}

fn absolute(path: &Path) -> Option<&str> {
    path.to_str()
        .filter(|s| path.is_absolute() && !s.chars().any(char::is_control))
}

impl Target<'_> {
    pub(crate) fn report(self) {
        let Some(token) = TOKEN.get() else { return };
        let mut out = std::io::stdout();
        if !out.is_terminal() {
            return;
        }
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return;
        };
        let sequence = self.sequence(token, std::process::id(), now.as_secs());
        let _ = out
            .write_all(sequence.as_bytes())
            .and_then(|()| out.flush());
    }

    fn sequence(self, token: &str, pid: u32, time: u64) -> String {
        const OVERHEAD: usize = "\x1b]7577;:mac=\x1b\\".len() + 64;
        let mut body = format!("pid={pid}:time={time}");
        let header_len = body.len();
        let resume = match self {
            Self::Agents(cwd) => Some((None, cwd)),
            // --resume resolves filenames before ids. Use the exact saved file,
            // including for sessions outside the default sessions directory.
            Self::Chat { file, cwd } => absolute(file).map(|file| (Some(file), cwd)),
            Self::Clear => None,
        };
        if let Some((file, cwd)) = resume {
            let _ = write!(
                body,
                ":argv={},{}",
                STANDARD.encode("prime-agent"),
                STANDARD.encode("--resume")
            );
            if let Some(file) = file {
                let _ = write!(body, ",{}", STANDARD.encode(file));
            }
            if let Some(cwd) = absolute(cwd) {
                let _ = write!(body, ":cwd={}", STANDARD.encode(cwd));
            }
        }
        // An ignored oversized report would leave the previous chat registered.
        if resume.is_none() || body.len() + OVERHEAD > 2048 {
            body.truncate(header_len);
            body.push_str(":clear=1");
        }
        let mac = Sha256::new()
            .chain_update(&body)
            .chain_update(b":")
            .chain_update(token)
            .finalize();
        let mut sequence = format!("\x1b]7577;{body}:mac=");
        for byte in mac {
            let _ = write!(sequence, "{byte:02x}");
        }
        sequence.push_str("\x1b\\");
        sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    #[test]
    fn published_clear_vector() {
        assert_eq!(Target::Clear.sequence(TOKEN, 74_877, 1_795_543_200),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\");
    }

    #[test]
    fn chat_and_picker_restore_distinct_literal_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let file = cwd.join("a b,ç.jsonl");
        let argv = format!(
            ":argv={},{}",
            STANDARD.encode("prime-agent"),
            STANDARD.encode("--resume")
        );
        let suffix = format!(":cwd={}:mac=", STANDARD.encode(cwd.to_str().unwrap()));
        let chat = Target::Chat { file: &file, cwd }.sequence(TOKEN, 1, 2);
        assert!(chat.contains(&format!(
            "{argv},{}{suffix}",
            STANDARD.encode(file.to_str().unwrap())
        )));
        assert!(!chat.contains(TOKEN));
        let picker = Target::Agents(cwd).sequence(TOKEN, 1, 2);
        assert!(picker.contains(&format!("{argv}{suffix}")));
    }

    #[test]
    fn unusable_targets_clear_the_previous_record() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for file in [
            Path::new("--help").to_owned(),
            cwd.join("bad\nfile"),
            cwd.join("x".repeat(2048)),
        ] {
            assert_eq!(
                Target::Chat { file: &file, cwd }.sequence(TOKEN, 1, 2),
                Target::Clear.sequence(TOKEN, 1, 2)
            );
        }
        assert!(!Target::Agents(Path::new("relative"))
            .sequence(TOKEN, 1, 2)
            .contains(":cwd="));
    }
}
