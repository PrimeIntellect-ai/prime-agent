//! Browser launch for OAuth login URLs: `$BROWSER` accepts an
//! absolute path, bare name, or Rex's `rex open` command. Fall back to the platform opener (darwin `open`, Windows
//! `rundll32 url.dll,FileProtocolHandler`, otherwise `xdg-open`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// True when `path` exists, is a regular file, and is executable on Unix.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Accept executable paths and Rex's documented two-word command. Never
/// interpret shell syntax or search the current directory for an opener.
fn resolve_browser_env(
    browser: Option<&OsStr>,
    path: Option<&OsStr>,
    url: &str,
) -> Option<(PathBuf, Vec<String>)> {
    std::env::split_paths(browser?).find_map(|candidate| {
        if candidate.to_string_lossy().chars().any(char::is_control) {
            return None;
        }
        let rex_open = candidate.as_os_str() == "rex open";
        let program = if rex_open {
            Path::new("rex")
        } else {
            &candidate
        };
        if !program.is_absolute() && program.file_name()? != program.as_os_str() {
            return None;
        }
        #[cfg(windows)]
        let program = &if program.extension().is_none() {
            program.with_extension("exe")
        } else if program.extension()?.eq_ignore_ascii_case("exe") {
            program.to_path_buf()
        } else {
            return None;
        };
        let resolved = if program.is_absolute() {
            is_executable_file(program).then(|| program.to_path_buf())?
        } else {
            std::env::split_paths(path?)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(program))
                .find(|file| is_executable_file(file))?
        };
        let args = if rex_open {
            vec!["open".to_owned(), url.to_owned()]
        } else {
            vec![url.to_owned()]
        };
        Some((resolved, args))
    })
}

fn opener_with_env(
    url: &str,
    browser_env: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> (PathBuf, Vec<String>) {
    if let Some(command) = resolve_browser_env(browser_env, path_env, url) {
        return command;
    }
    #[cfg(target_os = "macos")]
    {
        (PathBuf::from("open"), vec![url.to_string()])
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        (PathBuf::from("xdg-open"), vec![url.to_string()])
    }
    #[cfg(windows)]
    {
        // Absolute System32 path (the TS dialog resolves it from
        // `SystemRoot`, defaulting to `C:\Windows`).
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let rundll32 = Path::new(&system_root)
            .join("System32")
            .join("rundll32.exe");
        (
            rundll32,
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
        )
    }
}

fn opener(url: &str) -> (PathBuf, Vec<String>) {
    opener_with_env(
        url,
        std::env::var_os("BROWSER").as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Open `url` in the user's browser. Fire-and-forget like the TS dialog:
/// the caller also shows the URL itself, so a failed launch never fails
/// the login.
pub fn open_in_browser(url: &str) {
    let (program, args) = opener(url);
    if let Ok(mut child) = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn make_executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&path, b"#!/bin/sh\n").expect("write test executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod test executable");
        }
        path
    }

    #[test]
    fn opener_selection() {
        let (program, args) = opener("https://example.com/login");
        assert!(!program.as_os_str().is_empty());
        assert!(!args.is_empty());
        assert!(args.iter().any(|arg| arg.contains("example.com")));
    }

    #[test]
    fn absolute_browser_env_resolves_executable_and_passes_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let browser = make_executable(dir.path(), "custom-browser");
        let url = "https://example.com/login?state=a";
        let (program, args) = opener_with_env(url, Some(browser.as_os_str()), None);
        assert!(program.is_absolute());
        assert_eq!(program, browser);
        assert_eq!(args, vec![url.to_string()]);
    }

    #[test]
    fn rex_open_passes_the_url_as_one_literal_argument() {
        let dir = tempfile::tempdir().unwrap();
        let rex = make_executable(dir.path(), "rex");
        let url = "https://example.com/login?a=1&b=$HOME;next";
        let browser = std::env::join_paths(["./ignored", "rex open"]).unwrap();
        let opener = opener_with_env(url, Some(&browser), Some(dir.path().as_os_str()));
        assert_eq!(opener, (rex, vec!["open".to_owned(), url.to_owned()]));
    }

    #[test]
    fn bare_browser_env_resolves_only_via_absolute_path_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rex_open = make_executable(dir.path(), "rex-open");
        let path_env = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("rel/bin"),
            dir.path(),
        ])
        .expect("join PATH");
        let url = "https://example.com/oauth";
        let (program, args) = opener_with_env(url, Some(OsStr::new("rex-open")), Some(&path_env));
        assert!(program.is_absolute());
        assert_eq!(program, rex_open);
        assert_eq!(args, vec![url.to_string()]);

        let relative_only_path =
            std::env::join_paths([Path::new(""), Path::new("."), Path::new("rel/bin")])
                .expect("join relative PATH");
        assert_eq!(
            resolve_browser_env(Some(OsStr::new("rex-open")), Some(&relative_only_path), url),
            None
        );
    }

    #[test]
    fn browser_env_list_skips_missing_relative_control_and_non_executable_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let subdir = dir.path().join("browser-dir");
        std::fs::create_dir_all(&subdir).expect("mkdir");
        #[cfg(unix)]
        let non_exec = dir.path().join("not-executable");
        #[cfg(unix)]
        std::fs::write(&non_exec, b"plain text").expect("write non-exec");
        let valid = make_executable(dir.path(), "valid-browser");
        let missing = dir.path().join("missing-browser");

        let mut entries: Vec<OsString> = vec![
            OsString::new(),
            OsString::from("./local-browser"),
            OsString::from("../parent-browser"),
            OsString::from("sub/browser"),
            OsString::from("."),
            OsString::from(".."),
            OsString::from("bad\nbrowser"),
            missing.into_os_string(),
            subdir.into_os_string(),
            OsString::from("missing-bare-browser"),
        ];
        #[cfg(unix)]
        entries.push(non_exec.into_os_string());
        entries.push(valid.clone().into_os_string());

        let browser_env = std::env::join_paths(&entries).expect("join BROWSER");
        let url = "https://example.com/callback";
        let (program, args) =
            opener_with_env(url, Some(&browser_env), Some(dir.path().as_os_str()));
        assert_eq!(program, valid);
        assert_eq!(args, vec![url.to_string()]);
    }

    #[test]
    fn relative_browser_paths_are_rejected_and_fall_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = make_executable(dir.path(), "rex-open");
        let _ = make_executable(dir.path(), "rex");
        let url = "https://example.com/login";
        let default = opener_with_env(url, None, None);
        for relative in [
            "./rex-open",
            "../rex-open",
            "sub/rex-open",
            "rex open/",
            ".",
            "..",
        ] {
            assert_eq!(
                opener_with_env(
                    url,
                    Some(OsStr::new(relative)),
                    Some(dir.path().as_os_str())
                ),
                default,
                "relative entry {relative} must fall back to platform opener"
            );
        }
    }

    #[test]
    fn empty_or_unset_browser_env_falls_back_to_platform_opener() {
        let url = "https://example.com/fallback";
        let default = opener_with_env(url, None, None);
        let empty = opener_with_env(url, Some(OsStr::new("")), None);
        let empty_list = std::env::join_paths(["", ""]).expect("join empty");
        let separators_only = opener_with_env(url, Some(&empty_list), None);
        let unresolved = opener_with_env(url, Some(OsStr::new("definitely-missing-browser")), None);

        assert_eq!(empty, default);
        assert_eq!(separators_only, default);
        assert_eq!(unresolved, default);
        #[cfg(target_os = "macos")]
        assert_eq!(default, (PathBuf::from("open"), vec![url.to_string()]));
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(default, (PathBuf::from("xdg-open"), vec![url.to_string()]));
    }

    #[cfg(windows)]
    #[test]
    fn browser_launch_uses_system32_program_and_dll_entrypoint_arguments() {
        let url = "https://example.com/login?state=a%20b&code=c";
        let (program, args) = opener_with_env(url, None, None);
        let command = Command::new(&program);
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let expected_program = Path::new(&system_root)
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
