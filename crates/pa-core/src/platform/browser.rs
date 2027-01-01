//! Browser launch for OAuth login URLs: the platform opener (the TS
//! login dialog's command table — darwin `open`, Windows
//! `rundll32 url.dll,FileProtocolHandler`, otherwise `xdg-open`).

use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
fn opener(url: &str) -> (&'static str, Vec<String>) {
    ("open", vec![url.to_string()])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn opener(url: &str) -> (&'static str, Vec<String>) {
    ("xdg-open", vec![url.to_string()])
}

#[cfg(windows)]
fn opener(url: &str) -> (String, Vec<String>) {
    // Absolute System32 path (the TS dialog resolves it from
    // `SystemRoot`, defaulting to `C:\Windows`).
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let rundll32 = std::path::Path::new(&system_root)
        .join("System32")
        .join("rundll32.exe");
    (
        rundll32.to_string_lossy().into_owned(),
        vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
    )
}

/// Open `url` in the user's browser. Fire-and-forget like the TS dialog:
/// the caller also shows the URL itself, so a failed launch never fails
/// the login.
fn validate_browser_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw
            .chars()
            .any(|c| c <= '\u{20}' || ('\u{7f}'..='\u{9f}').contains(&c))
    {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    match parsed.scheme() {
        "http" | "https" => Some(parsed.to_string()),
        _ => None,
    }
}

pub fn open_in_browser(url: &str) {
    let Some(safe_url) = validate_browser_url(url) else {
        return;
    };
    let (program, args) = opener(&safe_url);
    let _ = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opener_selection() {
        let (program, args) = opener("https://example.com/login");
        assert!(!program.is_empty());
        assert!(!args.is_empty());
        assert!(args.iter().any(|arg| arg.contains("example.com")));
    }

    #[test]
    fn validate_browser_url_allows_only_clean_http_and_https_urls() {
        assert_eq!(
            validate_browser_url("https://example.com/login?a=1"),
            Some("https://example.com/login?a=1".to_string())
        );
        assert_eq!(
            validate_browser_url("http://localhost:8080/callback"),
            Some("http://localhost:8080/callback".to_string())
        );
        for bad in [
            "",
            "-a",
            "--help",
            "file:///etc/passwd",
            "file://evil/share",
            "javascript:alert(1)",
            "mailto:user@example.com",
            "https://example.com/a\nb",
            "https://example.com/a\x1bb",
            "https://example.com/has space",
        ] {
            assert_eq!(
                validate_browser_url(bad),
                None,
                "expected validate_browser_url to reject {bad:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn browser_launch_uses_system32_program_and_dll_entrypoint_arguments() {
        let url = "https://example.com/login?state=a%20b&code=c";
        let (program, args) = opener(url);
        let command = Command::new(&program);
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let expected_program = std::path::Path::new(&system_root)
            .join("System32")
            .join("rundll32.exe");
        assert_eq!(
            (command.get_program(), args),
            (
                expected_program.as_os_str(),
                vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
            )
        );
    }
}
