use std::path::Path;

pub fn path_command_argument(text: &str, command: &str) -> Option<String> {
    if text == command {
        return None;
    }
    let rest = text.strip_prefix(&format!("{command} "))?;
    let rest = rest.trim_start();
    let first = rest.chars().next()?;
    if first == '"' || first == '\'' {
        let quoted = rest.chars().skip(1).collect::<String>();
        let close = quoted.find(first)?;
        return Some(quoted[..close].to_string());
    }
    match rest.find(char::is_whitespace) {
        Some(index) => Some(rest[..index].to_string()),
        None => Some(rest.to_string()),
    }
}

#[must_use]
pub fn share_viewer_url(gist_id: &str) -> String {
    let base = std::env::var("PI_SHARE_VIEWER_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SHARE_VIEWER_URL.to_string());
    format!("{base}#{gist_id}")
}

const DEFAULT_SHARE_VIEWER_URL: &str = "https://pi.dev/session/";

#[must_use]
pub fn gist_id_from_url(url: &str) -> Option<&str> {
    let url = url.trim();
    let segment = url.rsplit('/').next()?;
    (!segment.is_empty()).then_some(segment)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhAuthStatus {
    Ok,
    NotLoggedIn,
    NotInstalled,
}

#[must_use]
pub fn probe_gh_auth() -> GhAuthStatus {
    let mut command = gh_probe_command();
    command.stdin(std::process::Stdio::null());
    let Ok(output) = command.args(["auth", "status"]).output() else {
        return GhAuthStatus::NotInstalled;
    };
    if output.status.success() {
        GhAuthStatus::Ok
    } else {
        GhAuthStatus::NotLoggedIn
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GistOutcome {
    pub gist_url: String,
    pub preview_url: String,
}

/// # Errors
///
/// Returns `Err` with the wait failure, the trimmed `gh` stderr on a
/// non-zero exit, or a parse failure.
pub async fn gist_outcome(child: tokio::process::Child) -> Result<GistOutcome, String> {
    let output = child
        .wait_with_output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim();
        return Err(if message.is_empty() {
            "Unknown error".to_string()
        } else {
            message.to_string()
        });
    }
    let gist_url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let gist_id = gist_id_from_url(&gist_url)
        .map(str::to_string)
        .ok_or_else(|| "Failed to parse gist ID from gh output".to_string())?;
    Ok(GistOutcome {
        gist_url,
        preview_url: share_viewer_url(&gist_id),
    })
}

/// # Errors
///
/// Returns `Err` when the OS cannot spawn the `gh` process.
pub fn spawn_gist_create(file: &Path) -> std::io::Result<tokio::process::Child> {
    gh_command()
        .args(["gist", "create", "--public=false"])
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

#[cfg(windows)]
fn gh_command() -> tokio::process::Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = tokio::process::Command::new("gh");
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(unix)]
fn gh_command() -> tokio::process::Command {
    tokio::process::Command::new("gh")
}

#[cfg(windows)]
fn gh_probe_command() -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = std::process::Command::new("gh");
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(unix)]
fn gh_probe_command() -> std::process::Command {
    std::process::Command::new("gh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_arguments_parse() {
        assert_eq!(path_command_argument("/export", "/export"), None);
        assert_eq!(
            path_command_argument("/export out.html", "/export"),
            Some("out.html".to_string())
        );
        assert_eq!(
            path_command_argument("/export   out.html  ", "/export"),
            Some("out.html".to_string())
        );
        assert_eq!(
            path_command_argument("/export \"my file.html\"", "/export"),
            Some("my file.html".to_string())
        );
        assert_eq!(
            path_command_argument("/export 'my file.jsonl' extra", "/export"),
            Some("my file.jsonl".to_string())
        );
        assert_eq!(
            path_command_argument("/export a b c", "/export"),
            Some("a".to_string())
        );
        assert_eq!(path_command_argument("/export \"unclosed", "/export"), None);
    }

    #[test]
    fn gist_ids_parse() {
        assert_eq!(
            gist_id_from_url("https://gist.github.com/user/abc123"),
            Some("abc123")
        );
        assert_eq!(gist_id_from_url("abc123"), Some("abc123"));
        assert_eq!(
            gist_id_from_url("https://gist.github.com/user/abc123/"),
            None
        );
    }

    #[test]
    fn share_viewer_urls() {
        // SAFETY: single-threaded test setup for a std::env var.
        std::env::remove_var("PI_SHARE_VIEWER_URL");
        assert_eq!(share_viewer_url("abc123"), "https://pi.dev/session/#abc123");
        std::env::set_var("PI_SHARE_VIEWER_URL", "https://example.test/view/");
        assert_eq!(
            share_viewer_url("abc123"),
            "https://example.test/view/#abc123"
        );
        std::env::set_var("PI_SHARE_VIEWER_URL", "");
        assert_eq!(share_viewer_url("abc123"), "https://pi.dev/session/#abc123");
        std::env::remove_var("PI_SHARE_VIEWER_URL");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gist_spawn_against_stub_gh() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let stub = r#"#!/bin/bash
case "$1" in
  auth) exit 0 ;;
  gist)
    if [ $# -lt 4 ] || [ ! -f "$4" ]; then
      echo "gist: upload file missing" >&2
      exit 1
    fi
    echo "https://gist.github.com/testuser/abc123"
    ;;
  *) echo "unsupported: $1" >&2; exit 1 ;;
esac
"#;
        std::fs::write(dir.path().join("gh"), stub).expect("write stub");
        let mut permissions = std::fs::metadata(dir.path().join("gh"))
            .expect("stat")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(dir.path().join("gh"), permissions).expect("chmod");
        let upload = dir.path().join("session.html");
        std::fs::write(&upload, "<html></html>").expect("write upload");

        let previous = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{}", dir.path().display(), previous));
        assert_eq!(probe_gh_auth(), GhAuthStatus::Ok);
        let child = spawn_gist_create(&upload).expect("spawn gh");
        let outcome = gist_outcome(child).await.expect("gist outcome");
        std::env::set_var("PATH", previous.clone());
        assert_eq!(outcome.gist_url, "https://gist.github.com/testuser/abc123");
        assert_eq!(outcome.preview_url, "https://pi.dev/session/#abc123");

        std::env::set_var("PATH", format!("{}:{}", dir.path().display(), previous));
        let child = spawn_gist_create(&dir.path().join("nope.html")).expect("spawn gh");
        let error = gist_outcome(child)
            .await
            .expect_err("missing upload must fail");
        std::env::set_var("PATH", previous.clone());
        assert_eq!(error, "gist: upload file missing");
    }
}
