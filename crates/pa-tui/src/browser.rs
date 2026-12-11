//! Browser launch for clicked hyperlinks: `$BROWSER` accepts an
//! absolute path, bare name, or Rex's `rex open` command. Fall back to darwin `open`, Windows
//! `rundll32 url.dll,FileProtocolHandler`, or `xdg-open` — the TUI opens them
//! itself because terminals gate native link handling while mouse reporting is
//! active. The opener always resolves to an absolute path: relative entries
//! and relative `PATH` directories are ignored.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The fixed `xdg-open` tool slots — searched in order, the first that
/// exists wins.
#[cfg(all(unix, not(target_os = "macos")))]
const XDG_OPEN_SLOTS: [&str; 3] = [
    "/usr/bin/xdg-open",
    "/usr/local/bin/xdg-open",
    "/bin/xdg-open",
];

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
) -> Option<(PathBuf, Vec<String>)> {
    if let Some(command) = resolve_browser_env(browser_env, path_env, url) {
        return Some(command);
    }
    #[cfg(target_os = "macos")]
    {
        Some((PathBuf::from("/usr/bin/open"), vec![url.to_string()]))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path = XDG_OPEN_SLOTS
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.exists())?;
        Some((path, vec![url.to_string()]))
    }
    #[cfg(windows)]
    {
        // Absolute System32 path (the TS dialog resolves it from
        // `SystemRoot`, defaulting to `C:\Windows`).
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let rundll32 = Path::new(&system_root)
            .join("System32")
            .join("rundll32.exe");
        Some((
            rundll32,
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
        ))
    }
}

fn opener(url: &str) -> Option<(PathBuf, Vec<String>)> {
    opener_with_env(
        url,
        std::env::var_os("BROWSER").as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Open `url` in the user's browser. Fire-and-forget: a failed launch never fails the click.
/// The child is reaped on a parked thread — an unwaited spawn would leak one zombie per click in
/// the long-running TUI.
pub(crate) fn open_in_browser(url: &str) {
    let Some((program, args)) = opener(url) else {
        return;
    };
    let Ok(mut child) = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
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
    fn the_opener_resolves_an_absolute_path_and_targets_the_url() {
        let (program, args) = opener("https://example.com/docs").expect("the platform opener");
        assert!(
            program.is_absolute(),
            "the opener never resolves through PATH: {program:?}"
        );
        assert!(args.iter().any(|arg| arg.contains("example.com")));
    }

    #[test]
    fn absolute_browser_env_resolves_executable_and_passes_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let browser = make_executable(dir.path(), "custom-browser");
        let url = "https://example.com/docs?a=1&b=2";
        let (program, args) = opener_with_env(url, Some(browser.as_os_str()), None)
            .expect("absolute BROWSER resolves");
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
        assert_eq!(
            opener.unwrap(),
            (rex, vec!["open".to_owned(), url.to_owned()])
        );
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
        let (program, args) = opener_with_env(url, Some(OsStr::new("rex-open")), Some(&path_env))
            .expect("bare BROWSER resolves from absolute PATH dir");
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
            opener_with_env(url, Some(&browser_env), Some(dir.path().as_os_str()))
                .expect("fallback list resolves to valid browser");
        assert_eq!(program, valid);
        assert_eq!(args, vec![url.to_string()]);
    }

    #[test]
    fn relative_browser_paths_are_rejected_and_fall_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = make_executable(dir.path(), "rex-open");
        let _ = make_executable(dir.path(), "rex");
        for relative in [
            "./rex-open",
            "../rex-open",
            "sub/rex-open",
            "rex open/",
            ".",
            "..",
        ] {
            assert_eq!(
                resolve_browser_env(
                    Some(OsStr::new(relative)),
                    Some(dir.path().as_os_str()),
                    "https://example.com"
                ),
                None,
                "relative entry {relative} must be rejected"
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
        if let Some((program, args)) = default {
            assert!(program.is_absolute());
            assert!(args.iter().any(|arg| arg.contains("example.com")));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_fallback_uses_system32_rundll32() {
        let url = "https://example.com/docs?a=1&b=2";
        let (program, args) = opener_with_env(url, None, None).expect("windows fallback");
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        let expected_program = Path::new(&system_root)
            .join("System32")
            .join("rundll32.exe");
        assert_eq!(
            (program, args),
            (
                expected_program,
                vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
            )
        );
    }
}
