//! Resolve the platform browser override for links and sign-in URLs.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Return an absolute program and literal arguments, leaving fallback and
/// process management to the caller.
#[must_use]
pub fn configured_opener(url: &str) -> Option<(PathBuf, Vec<String>)> {
    let browser = std::env::var_os("BROWSER")?;
    resolve_browser_env(Some(&browser), std::env::var_os("PATH").as_deref(), url)
}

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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rex_open_passes_the_url_as_one_literal_argument() {
        let dir = tempfile::tempdir().unwrap();
        let rex = make_executable(dir.path(), "rex");
        let url = "https://example.com/login?a=1&b=$HOME;next";
        let path = dir.path().as_os_str();
        let browser = std::env::join_paths(["./ignored", "rex open"]).unwrap();
        assert_eq!(
            resolve_browser_env(Some(&browser), Some(path), url),
            Some((rex, vec!["open".to_owned(), url.to_owned()]))
        );
        for entry in [
            "rex open/",
            "rex open --other",
            "rex open
",
        ] {
            assert_eq!(
                resolve_browser_env(Some(OsStr::new(entry)), Some(path), url),
                None
            );
        }
    }

    #[test]
    fn bare_names_require_absolute_search_directories() {
        let dir = tempfile::tempdir().unwrap();
        let browser = make_executable(dir.path(), "rex-open");
        let path = std::env::join_paths([Path::new(""), Path::new("."), dir.path()]).unwrap();
        let url = "https://example.com";
        let resolve = |entry: &str| resolve_browser_env(Some(OsStr::new(entry)), Some(&path), url);
        assert_eq!(resolve("rex-open"), Some((browser, vec![url.to_owned()])));
        for entry in ["", "./rex-open", "../rex-open", "sub/rex-open", ".", ".."] {
            assert_eq!(resolve(entry), None);
        }
        let relative = std::env::join_paths(["", ".", "rel/bin"]).unwrap();
        assert_eq!(
            resolve_browser_env(Some(OsStr::new("rex-open")), Some(&relative), url),
            None
        );
    }

    #[test]
    fn prefer_the_first_usable_executable_or_leave_the_fallback_to_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://example.com";
        assert_eq!(resolve_browser_env(None, None, url), None);
        let mut entries = vec![dir.path().to_owned(), dir.path().join("missing")];
        #[cfg(unix)]
        {
            let file = dir.path().join("not-executable");
            std::fs::write(&file, b"plain text").unwrap();
            entries.push(file);
        }
        #[cfg(windows)]
        {
            let file = dir.path().join("browser.cmd");
            std::fs::write(&file, b"").unwrap();
            entries.push(file);
        }
        let resolve = |entries: &[PathBuf]| {
            resolve_browser_env(Some(&std::env::join_paths(entries).unwrap()), None, url)
        };
        assert_eq!(resolve(&entries), None);
        let first = make_executable(dir.path(), "my browser");
        entries.push(first.clone());
        entries.push(make_executable(dir.path(), "second"));
        assert_eq!(resolve(&entries), Some((first, vec![url.to_owned()])));
    }
}
