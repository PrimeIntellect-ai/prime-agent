use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use super::release::update_user_agent;

pub const ENV_PREFIX: &str = "PRIME_AGENT_RUST_PREFIX";
pub const ENV_INSTALLER_URL: &str = "PRIME_AGENT_RUST_INSTALLER_URL";
pub const ENV_RELEASE_CHANNEL: &str = "PRIME_AGENT_RELEASE_CHANNEL";
pub const ENV_DOWNLOAD_BASE_URL: &str = "PRIME_AGENT_DOWNLOAD_BASE_URL";
pub const DEFAULT_DOWNLOAD_BASE_URL: &str = "https://pub-728493de92a943e2a9b2d17b4719f318.r2.dev";

pub const OFFICIAL_INSTALLER_URL: &str = "https://app.primeintellect.ai/prime-agent/install.sh";
pub const BETA_INSTALLER_FILE: &str = "install-beta.sh";

const BUNDLED_INSTALLER: &str = include_str!("../../../../install-rust.sh");

const PAYLOAD_BINARY: &str = if cfg!(windows) {
    "prime-agent.exe"
} else {
    "prime-agent"
};

const SCRIPT_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const LAUNCHER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[must_use]
pub fn installer_script_url(channel: Option<&str>) -> String {
    if let Ok(url) = std::env::var(ENV_INSTALLER_URL) {
        if !url.trim().is_empty() {
            return url;
        }
    }
    match channel {
        Some("beta") => format!(
            "{}/{BETA_INSTALLER_FILE}",
            download_base_url().trim_end_matches('/')
        ),
        _ => OFFICIAL_INSTALLER_URL.to_string(),
    }
}

#[must_use]
pub fn download_base_url() -> String {
    std::env::var(ENV_DOWNLOAD_BASE_URL)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DOWNLOAD_BASE_URL.to_string())
}

#[must_use]
pub fn install_prefix() -> PathBuf {
    if let Some(prefix) = std::env::var_os(ENV_PREFIX) {
        if !prefix.is_empty() {
            return PathBuf::from(prefix);
        }
    }
    if let Some(prefix) = running_installer_prefix() {
        return prefix;
    }
    pa_types::platform::home_dir()
        .unwrap_or_default()
        .join(".local")
}

#[must_use]
pub fn target_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// # Errors
/// Returns an error naming the machine when no continuous build is published for its platform.
pub fn current_target() -> Result<&'static str> {
    target_for(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
        anyhow!(
            "{}",
            no_build_message(std::env::consts::OS, std::env::consts::ARCH)
        )
    })
}

#[must_use]
pub fn no_build_message(os: &str, arch: &str) -> String {
    format!(
        "no rust build is published for {os} {arch} (the release channel \
         builds aarch64-apple-darwin, x86_64-apple-darwin, \
         aarch64-unknown-linux-gnu, x86_64-unknown-linux-gnu, and \
         x86_64-pc-windows-msvc)"
    )
}

#[must_use]
pub fn running_commit(version: &str) -> Option<&str> {
    let (_, commit) = version.trim().rsplit_once("-continuous.")?;
    let hex =
        (7..=40).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit());
    hex.then_some(commit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerOutput {
    Inherit,
    Capture,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateFailure {
    pub message: String,
}

/// # Errors
/// Returns the failure message for every non-installing outcome (see
/// [`run_installer_from`]).
pub async fn run_installer(
    channel: Option<&'static str>,
    output: InstallerOutput,
) -> std::result::Result<Installed, UpdateFailure> {
    let prefix = install_prefix();
    let channel = channel.or_else(|| installed_channel(&prefix));
    run_installer_from(&installer_script_url(channel), &prefix, channel, output).await
}

/// # Errors
/// Returns the failure message for every non-installing outcome.
pub async fn run_installer_from(
    url: &str,
    prefix: &Path,
    channel: Option<&'static str>,
    output: InstallerOutput,
) -> std::result::Result<Installed, UpdateFailure> {
    current_target().map_err(|error| UpdateFailure {
        message: format!("{error:#}"),
    })?;
    let (script, handle) = fetch_script(url).await.map_err(|error| UpdateFailure {
        message: format!("could not download the installer from {url}: {error:#}"),
    })?;
    let result = execute_script(&handle, &[], prefix, channel, output).await;
    let _ = std::fs::remove_file(&script);
    result?;
    let version = launcher_version(prefix).await;
    Ok(Installed { version })
}

/// # Errors
/// Returns the failure message when the script cannot be written or run,
/// or exits nonzero (its own message already streamed to the terminal).
pub async fn run_bundled_installer(
    prefix: &Path,
    args: &[&std::ffi::OsStr],
) -> std::result::Result<Installed, UpdateFailure> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let (script, mut handle) =
        write_script(BUNDLED_INSTALLER.as_bytes()).map_err(|error| UpdateFailure {
            message: format!("could not write the bundled installer: {error:#}"),
        })?;
    #[cfg(windows)]
    if caller_owns_payload(prefix) {
        // Windows refuses to rename a directory that contains a running image, so the publish step can only succeed after this process exits.
        if let Err(error) = local_mode_preflight(&handle, prefix, args).await {
            let _ = std::fs::remove_file(&script);
            return Err(error);
        }
        handle.seek(SeekFrom::Start(0)).map_err(|error| {
            let _ = std::fs::remove_file(&script);
            UpdateFailure {
                message: format!("could not run the installer: {error}"),
            }
        })?;
        let shell = trusted_shell().inspect_err(|_| {
            let _ = std::fs::remove_file(&script);
        })?;
        let mut command = installer_child(&shell, prefix, None);
        command
            .arg("-s")
            .arg("--")
            .args(args)
            .stdin(std::process::Stdio::from(handle));
        crate::platform::process::set_new_process_group(command.as_std_mut());
        command.env(
            "PRIME_AGENT_INSTALLER_PARENT_PID",
            std::process::id().to_string(),
        );
        let spawned = command.spawn();
        let _ = std::fs::remove_file(&script);
        spawned.map_err(|error| UpdateFailure {
            message: format!("could not run the installer: {error}"),
        })?;
        return Ok(Installed { version: None });
    }
    let result = execute_script(&handle, args, prefix, None, InstallerOutput::Inherit).await;
    let _ = std::fs::remove_file(&script);
    result?;
    Ok(Installed {
        version: installed_version(prefix),
    })
}

#[must_use]
fn installer_prefix_of(exe: &Path) -> Option<PathBuf> {
    let payload = exe.parent()?;
    let share = payload.parent()?;
    let owned = exe.file_name()? == PAYLOAD_BINARY
        && payload.file_name()? == "prime-agent"
        && share.file_name()? == "share";
    let prefix = share.parent()?;
    (owned && installed_channel(prefix).is_some()).then(|| prefix.to_path_buf())
}

#[must_use]
pub fn running_installer_prefix() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(not(windows))]
    let exe = exe.canonicalize().ok()?;
    installer_prefix_of(&exe)
}

#[must_use]
pub fn caller_owns_payload(prefix: &Path) -> bool {
    #[cfg(not(windows))]
    {
        let _ = prefix;
        false
    }
    #[cfg(windows)]
    {
        running_installer_prefix().is_some_and(|self_prefix| self_prefix == prefix)
        // Windows canonicalizes to the `\\?\` verbatim spelling, which cannot serve as a prefix.
    }
}

// Windows rename rule: a running image locks its directory, so publication can only happen after this process exits.
#[cfg(windows)]
async fn local_mode_preflight(
    script: &std::fs::File,
    prefix: &Path,
    args: &[&std::ffi::OsStr],
) -> std::result::Result<(), UpdateFailure> {
    let shell = trusted_shell()?;
    let mut command = installer_child(&shell, prefix, None);
    command
        .arg("-s")
        .arg("--")
        .args(args)
        .stdin(std::process::Stdio::from(script.try_clone().map_err(
            |error| UpdateFailure {
                message: format!("could not run the installer: {error}"),
            },
        )?));
    if args.first().copied() == Some(std::ffi::OsStr::new("--rollback")) {
        command.env("PRIME_AGENT_ROLLBACK_CHECK", "1");
    } else {
        command.env("PRIME_AGENT_ARCHIVE_CHECK", "1");
    }
    let output = command.output().await.map_err(|error| UpdateFailure {
        message: format!("could not run the installer: {error}"),
    })?;
    if output.status.success() {
        return Ok(());
    }
    let refusal =
        output_tail(&output).unwrap_or_else(|| "the installer refused the request".to_string());
    Err(UpdateFailure { message: refusal })
}

fn normalize_marker_bytes(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let bytes = match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] | [0xFF, 0xFE, rest @ ..] | [0xFE, 0xFF, rest @ ..] => rest,
        _ => bytes,
    };
    if bytes.contains(&0) {
        std::borrow::Cow::Owned(
            bytes
                .iter()
                .copied()
                .filter(|byte| *byte != 0)
                .collect::<Vec<u8>>(),
        )
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

fn installed_version(prefix: &Path) -> Option<String> {
    let bytes = std::fs::read(prefix.join("share/prime-agent/.prime-agent-install")).ok()?;
    let normalized = normalize_marker_bytes(&bytes).into_owned();
    let marker = String::from_utf8_lossy(&normalized);
    let version = marker.lines().nth(1)?.strip_prefix("version ")?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

#[must_use]
pub fn installed_channel(prefix: &Path) -> Option<&'static str> {
    let bytes = std::fs::read(prefix.join("share/prime-agent/.prime-agent-install")).ok()?;
    let bytes = normalize_marker_bytes(&bytes);
    let marker = String::from_utf8_lossy(&bytes);
    let channel = marker
        .lines()
        .next()?
        .trim()
        .strip_prefix("install-rust.sh channel ")?
        .trim();
    match channel {
        "stable" => Some("stable"),
        "beta" => Some("beta"),
        _ => None,
    }
}

// install.ps1's Set-Content can write the marker UTF-16 (NUL-interleaved, BOM not valid UTF-8) or BOM-prefixed: flatten NULs and strip a leading BOM.
async fn fetch_script(url: &str) -> Result<(PathBuf, std::fs::File)> {
    anyhow::ensure!(
        super::is_secure_update_url(url),
        "{}",
        super::INSECURE_UPDATE_URL_MESSAGE
    );
    let response = super::update_client()
        .get(url)
        .header("User-Agent", update_user_agent(env!("CARGO_PKG_VERSION")))
        .timeout(SCRIPT_FETCH_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("request {url}"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .with_context(|| "read the installer script")?;
    if !status.is_success() {
        anyhow::bail!("download {url} returned {status}");
    }
    if bytes.is_empty() {
        anyhow::bail!("the installer script at {url} was empty");
    }
    write_script(&bytes)
}

fn write_script(bytes: &[u8]) -> Result<(PathBuf, std::fs::File)> {
    let script = std::env::temp_dir().join(format!(
        "prime-agent-update-{}.sh",
        uuid::Uuid::now_v7().simple()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut script_file = options
        .open(&script)
        .with_context(|| format!("create {}", script.display()))?;
    script_file
        .write_all(bytes)
        .with_context(|| format!("write {}", script.display()))?;
    script_file
        .seek(SeekFrom::Start(0))
        .with_context(|| format!("rewind {}", script.display()))?;
    Ok((script, script_file))
}

#[cfg(not(windows))]
fn trusted_shell() -> PathBuf {
    PathBuf::from("/bin/sh")
}

// Owner-only: the default umask would leave other users of the shared temp directory a write window.
#[cfg(windows)]
fn trusted_shell() -> std::result::Result<std::path::PathBuf, UpdateFailure> {
    crate::platform::shell::default_kernel_bash_shell()
        .map(std::path::PathBuf::from)
        .ok_or_else(|| UpdateFailure {
            message: "could not run the installer: no Git Bash found at \
                  the trusted install roots \
                  (C:\\Program Files\\Git\\bin\\bash.exe); install \
                  Git for Windows (https://git-scm.com/download/win) \
                  to update from this machine"
                .to_string(),
        })
}

fn installer_child(
    shell: &Path,
    prefix: &Path,
    channel: Option<&'static str>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(shell);
    command.env(ENV_PREFIX, prefix);
    command.env_remove("PRIME_AGENT_ROLLBACK_CHECK");
    command.env_remove("PRIME_AGENT_ARCHIVE_CHECK");
    if let Some(channel) = channel.or_else(|| installed_channel(prefix)) {
        command.env(ENV_RELEASE_CHANNEL, channel);
    }
    command
}

async fn execute_script(
    script: &std::fs::File,
    args: &[&std::ffi::OsStr],
    prefix: &Path,
    channel: Option<&'static str>,
    output: InstallerOutput,
) -> std::result::Result<(), UpdateFailure> {
    #[cfg(windows)]
    let shell = trusted_shell()?;
    #[cfg(not(windows))]
    let shell = trusted_shell();
    let stdin = std::process::Stdio::from(script.try_clone().map_err(|error| UpdateFailure {
        message: format!("could not run the installer: {error}"),
    })?);
    let mut command = installer_child(&shell, prefix, channel);
    command.arg("-s").arg("--").args(args).stdin(stdin);
    match output {
        InstallerOutput::Inherit => {
            let status = command.status().await.map_err(|error| UpdateFailure {
                message: format!("could not run the installer: {error}"),
            })?;
            if status.success() {
                return Ok(());
            }
            Err(UpdateFailure {
                message: match status.code() {
                    Some(code) => format!(
                        "the installer exited with code {code}; the current install was kept"
                    ),
                    None => {
                        "the installer was terminated by a signal; the current install was kept"
                            .to_string()
                    }
                },
            })
        }
        InstallerOutput::Capture => {
            #[cfg(unix)]
            crate::platform::process::set_new_session(command.as_std_mut());
            let captured = command.output().await.map_err(|error| UpdateFailure {
                message: format!("could not run the installer: {error}"),
            })?;
            if captured.status.success() {
                return Ok(());
            }
            let tail = output_tail(&captured);
            let detail = tail.map_or_else(String::new, |tail| format!(":\n{tail}"));
            Err(UpdateFailure {
                message: match captured.status.code() {
                    Some(code) => {
                        format!("the installer exited with code {code}{detail}")
                    }
                    None => {
                        format!("the installer was terminated by a signal{detail}")
                    }
                },
            })
        }
    }
}

fn output_tail(captured: &std::process::Output) -> Option<String> {
    let stderr = String::from_utf8_lossy(&captured.stderr);
    let mut last_stderr: Vec<String> = stderr
        .lines()
        .rev()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        // No controlling tty and stdin is the script, so the script cannot open /dev/tty to prompt.
        .take(3)
        .collect();
    if last_stderr.is_empty() {
        let stdout = String::from_utf8_lossy(&captured.stdout);
        last_stderr = stdout
            .lines()
            .rev()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .take(1)
            .collect();
    }
    last_stderr.reverse();
    let joined = last_stderr.join("\n");
    (!joined.is_empty()).then_some(joined)
}

async fn launcher_version(prefix: &Path) -> Option<String> {
    #[cfg(windows)]
    const LAUNCHER_NAMES: [&str; 2] = ["prime-agent.cmd", "prime-agent"];
    #[cfg(not(windows))]
    const LAUNCHER_NAMES: [&str; 2] = ["prime-agent", "prime-agent-rust"];
    for name in LAUNCHER_NAMES {
        let launcher = prefix.join("bin").join(name);
        if !launcher.is_file() {
            continue;
        }
        let probe = tokio::process::Command::new(&launcher)
            .arg("--version")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let Ok(output) = tokio::time::timeout(LAUNCHER_PROBE_TIMEOUT, probe).await else {
            continue;
        };
        let Ok(output) = output else {
            continue;
        };
        let first = String::from_utf8_lossy(&output.stdout);
        let version = first.lines().next().map(str::trim).unwrap_or_default();
        if running_commit(version).is_some() {
            return Some(version.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    // Windows CreateProcess cannot exec a sh script; Rust runs .cmd through cmd.exe.
    use super::*;

    #[tokio::test]
    async fn an_insecure_installer_url_is_refused_before_any_request() {
        let error = fetch_script("ftp://example.com/install.sh")
            .await
            .expect_err("an insecure installer URL is refused");
        assert_eq!(error.to_string(), super::super::INSECURE_UPDATE_URL_MESSAGE);
    }

    #[test]
    fn target_for_covers_the_published_matrix() {
        assert_eq!(target_for("macos", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_for("macos", "x86_64"), Some("x86_64-apple-darwin"));
        assert_eq!(
            target_for("linux", "x86_64"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            target_for("linux", "aarch64"),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            target_for("windows", "x86_64"),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(target_for("windows", "aarch64"), None);
        assert_eq!(target_for("freebsd", "x86_64"), None);
        let message = no_build_message("windows", "aarch64");
        assert!(message.contains("windows aarch64"), "{message}");
        assert!(message.contains("x86_64-pc-windows-msvc"), "{message}");
    }

    #[test]
    fn installed_channel_reads_the_ps1_encoded_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&payload).unwrap();
        let cases: [(&str, Vec<u8>, &str); 4] = [
            (
                "utf-16le",
                {
                    let text: Vec<u16> = "install-rust.sh channel beta\nversion 1\n"
                        .encode_utf16()
                        .collect();
                    let mut bytes = vec![0xFF, 0xFE];
                    for unit in &text {
                        bytes.extend_from_slice(&unit.to_le_bytes());
                    }
                    bytes
                },
                "beta",
            ),
            (
                "utf-8-bom",
                {
                    let mut bytes = vec![0xEF, 0xBB, 0xBF];
                    bytes.extend_from_slice(b"install-rust.sh channel stable\nversion 1\n");
                    bytes
                },
                "stable",
            ),
            (
                "utf-16be",
                {
                    let text: Vec<u16> = "install-rust.sh channel stable\nversion 1\n"
                        .encode_utf16()
                        .collect();
                    let mut bytes = vec![0xFE, 0xFF];
                    for unit in &text {
                        bytes.extend_from_slice(&unit.to_be_bytes());
                    }
                    bytes
                },
                "stable",
            ),
            (
                "ascii",
                b"install-rust.sh channel stable\nversion 1\n".to_vec(),
                "stable",
            ),
        ];
        for (name, bytes, expected) in cases {
            std::fs::write(payload.join(".prime-agent-install"), &bytes).unwrap();
            assert_eq!(
                installed_channel(&prefix),
                Some(expected),
                "{name}: the ps1-era encoding reads back as its ASCII channel"
            );
            assert_eq!(
                installed_version(&prefix).as_deref(),
                Some("1"),
                "{name}: the version line of an encoded marker reads too"
            );
        }
    }

    #[test]
    fn installed_channel_reads_the_publish_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        assert_eq!(installed_channel(&prefix), None);
        let share = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::write(
            share.join(".prime-agent-install"),
            "install-rust.sh channel beta\nversion 0.10.0\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), Some("beta"));
        std::fs::write(
            share.join(".prime-agent-install"),
            "install-rust.sh channel stable\nversion 0.10.0\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), Some("stable"));
        std::fs::write(share.join(".prime-agent-install"), "nightly\n").unwrap();
        assert_eq!(installed_channel(&prefix), None);
        std::fs::write(
            share.join(".prime-agent-install"),
            "other installer channel beta\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), None);
        std::fs::write(share.join(".prime-agent-install"), "channel beta\n").unwrap();
        assert_eq!(installed_channel(&prefix), None);
    }

    #[test]
    fn installer_prefix_of_needs_the_payload_path_and_the_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&payload).unwrap();
        let exe = payload.join(PAYLOAD_BINARY);
        assert_eq!(installer_prefix_of(&exe), None, "no marker: not owned");
        std::fs::write(
            payload.join(".prime-agent-install"),
            "install-rust.sh channel beta\nversion 0.9.9-beta.10\n",
        )
        .unwrap();
        assert_eq!(installer_prefix_of(&exe), Some(prefix.clone()));
        assert_eq!(installed_version(&prefix).as_deref(), Some("0.9.9-beta.10"));
        assert_eq!(installer_prefix_of(&payload.join("other")), None);
        assert_eq!(
            installer_prefix_of(&prefix.join("releases/0.9.8/prime-agent")),
            None
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn caller_owns_payload_stays_false_for_a_staged_prefix_on_unix() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(
            payload.join(".prime-agent-install"),
            "install-rust.sh channel beta\nversion 0.9.9-beta.10\n",
        )
        .unwrap();
        assert!(
            !caller_owns_payload(&prefix),
            "unix renames never fight a running image"
        );
    }

    #[test]
    #[cfg(windows)]
    fn caller_owns_payload_needs_the_running_image_on_windows() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(
            payload.join(".prime-agent-install"),
            "install-rust.sh channel beta\nversion 0.9.9-beta.10\n",
        )
        .unwrap();
        assert!(
            !caller_owns_payload(&prefix),
            "a staged prefix never names this process's own image"
        );
    }

    #[cfg(unix)]
    fn serve(body: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("local address");
        std::thread::spawn(move || {
            use std::io::Write as _;
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match std::io::Read::read(&mut stream, &mut byte) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => head.push(byte[0]),
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{address}/install.sh")
    }

    struct Preserve {
        #[cfg_attr(not(unix), allow(dead_code))]
        session_file: PathBuf,
        #[cfg_attr(not(unix), allow(dead_code))]
        bytes: Vec<u8>,
    }

    impl Preserve {
        fn new(root: &Path) -> Self {
            let session_file = root
                .join("home")
                .join(".prime/agent/sessions/session.jsonl");
            std::fs::create_dir_all(session_file.parent().expect("session dir"))
                .expect("session dir");
            let bytes =
                b"{\"type\":\"user_message\",\"content\":\"the session the update must preserve\"}\n"
                    .to_vec();
            std::fs::write(&session_file, &bytes).expect("write session file");
            Self {
                session_file,
                bytes,
            }
        }

        #[cfg(unix)]
        fn assert_untouched(&self) {
            let observed =
                std::fs::read(&self.session_file).expect("session file survives the update");
            assert_eq!(
                observed, self.bytes,
                "the session store is byte-identical after the update"
            );
        }
    }

    #[cfg(unix)]
    const MOCK_INSTALLER: &str = r#"#!/bin/sh
set -eu
# Fails only under a controlling terminal (a developer run or `script`); headless CI has none.
if ( : <>/dev/tty ) 2>/dev/null || [ -t 0 ]; then echo "the captured installer reached the terminal" >&2; exit 9; fi
mkdir -p "${PRIME_AGENT_RUST_PREFIX}/bin"
printf '#!/bin/sh\necho "9.9.9-continuous.0123456789abcdef"\n' > "${PRIME_AGENT_RUST_PREFIX}/bin/prime-agent"
chmod 0755 "${PRIME_AGENT_RUST_PREFIX}/bin/prime-agent"
printf '%s' "${PRIME_AGENT_RELEASE_CHANNEL:-}" > "${PRIME_AGENT_RUST_PREFIX}/channel"
echo "installed: 9.9.9-continuous.0123456789abcdef"
"#;

    #[cfg(unix)]
    const LEGACY_INSTALLER: &str = r#"#!/bin/sh
set -eu
mkdir -p "${PRIME_AGENT_RUST_PREFIX}/bin"
printf '#!/bin/sh\necho "9.9.8-continuous.fedcba9876543210"\n' > "${PRIME_AGENT_RUST_PREFIX}/bin/prime-agent-rust"
chmod 0755 "${PRIME_AGENT_RUST_PREFIX}/bin/prime-agent-rust"
echo "installed: 9.9.8-continuous.fedcba9876543210"
"#;

    fn sandbox() -> (tempfile::TempDir, Preserve, PathBuf) {
        let root = tempfile::tempdir().expect("sandbox root");
        let preserve = Preserve::new(root.path());
        let prefix = root.path().join("prefix/.local");
        std::fs::create_dir_all(&prefix).expect("prefix");
        (root, preserve, prefix)
    }

    #[test]
    fn the_installer_url_follows_the_channel() {
        let prior_override = std::env::var(ENV_INSTALLER_URL).ok();
        let prior_base = std::env::var(ENV_DOWNLOAD_BASE_URL).ok();
        std::env::remove_var(ENV_INSTALLER_URL);
        std::env::remove_var(ENV_DOWNLOAD_BASE_URL);
        assert_eq!(
            installer_script_url(Some("stable")),
            "https://app.primeintellect.ai/prime-agent/install.sh"
        );
        assert_eq!(installer_script_url(None), OFFICIAL_INSTALLER_URL);
        assert_eq!(
            installer_script_url(Some("beta")),
            "https://pub-728493de92a943e2a9b2d17b4719f318.r2.dev/install-beta.sh"
        );
        std::env::set_var(ENV_DOWNLOAD_BASE_URL, "https://mirror.example/");
        assert_eq!(
            installer_script_url(Some("beta")),
            "https://mirror.example/install-beta.sh"
        );
        assert_eq!(installer_script_url(Some("stable")), OFFICIAL_INSTALLER_URL);
        std::env::set_var(ENV_INSTALLER_URL, "http://127.0.0.1:9/pinned.sh");
        assert_eq!(
            installer_script_url(Some("beta")),
            "http://127.0.0.1:9/pinned.sh"
        );
        assert_eq!(
            installer_script_url(Some("stable")),
            "http://127.0.0.1:9/pinned.sh"
        );
        for (name, prior) in [
            (ENV_INSTALLER_URL, prior_override),
            (ENV_DOWNLOAD_BASE_URL, prior_base),
        ] {
            match prior {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn the_target_matrix_covers_the_published_builds() {
        assert_eq!(target_for("macos", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(target_for("macos", "x86_64"), Some("x86_64-apple-darwin"));
        assert_eq!(
            target_for("linux", "x86_64"),
            Some("x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            target_for("linux", "aarch64"),
            Some("aarch64-unknown-linux-gnu")
        );
        assert_eq!(
            target_for("windows", "x86_64"),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(target_for("windows", "aarch64"), None);
        assert!(
            current_target().is_ok(),
            "the test matrix runs on a supported platform"
        );
    }

    #[test]
    fn running_commit_reads_the_continuous_stamp() {
        assert_eq!(
            running_commit("0.5.2-continuous.07f42eaa3a6159f942c6c24beb0352ce120a192c"),
            Some("07f42eaa3a6159f942c6c24beb0352ce120a192c")
        );
        assert_eq!(
            running_commit(" 9.9.9-continuous.0123456 "),
            Some("0123456")
        );
        assert_eq!(
            running_commit("0.5.2"),
            None,
            "a dev build carries no stamp"
        );
        assert_eq!(
            running_commit("2.31.4"),
            None,
            "the TypeScript product's version never reads as a rust commit"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn the_requested_channel_wins_over_the_install_marker() {
        let (root, _preserve, prefix) = sandbox();
        let share = prefix.join("share/prime-agent");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::write(
            share.join(".prime-agent-install"),
            "install-rust.sh channel beta\nversion 0.10.0\n",
        )
        .unwrap();
        let url = serve(MOCK_INSTALLER);
        run_installer_from(&url, &prefix, Some("stable"), InstallerOutput::Capture)
            .await
            .expect("the funnel installs");
        assert_eq!(
            std::fs::read_to_string(prefix.join("channel")).unwrap(),
            "stable"
        );
        let url = serve(MOCK_INSTALLER);
        run_installer_from(&url, &prefix, None, InstallerOutput::Capture)
            .await
            .expect("the funnel installs");
        assert_eq!(
            std::fs::read_to_string(prefix.join("channel")).unwrap(),
            "beta"
        );
        drop(root);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn the_funnel_runs_the_downloaded_installer_and_preserves_the_session_store() {
        let (root, preserve, prefix) = sandbox();
        let installed = run_installer_from(
            &serve(MOCK_INSTALLER),
            &prefix,
            None,
            InstallerOutput::Capture,
        )
        .await
        .expect("the funnel installs the mock build");
        assert_eq!(
            installed.version.as_deref(),
            Some("9.9.9-continuous.0123456789abcdef"),
            "the probe reads the launcher's own --version answer"
        );
        let launcher = prefix.join("bin/prime-agent");
        assert!(launcher.is_file(), "the launcher landed");
        let mode = std::fs::metadata(&launcher).expect("launcher metadata");
        assert!(unix_mode_is_executable(&mode), "the launcher is executable");
        preserve.assert_untouched();
        drop(root);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn the_probe_still_reads_a_pre_takeover_launchers_version() {
        let (root, _preserve, prefix) = sandbox();
        let installed = run_installer_from(
            &serve(LEGACY_INSTALLER),
            &prefix,
            None,
            InstallerOutput::Capture,
        )
        .await
        .expect("the funnel installs the legacy-named build");
        assert_eq!(
            installed.version.as_deref(),
            Some("9.9.8-continuous.fedcba9876543210"),
            "the pre-takeover launcher answers through the probe"
        );
        drop(root);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn a_failed_installer_keeps_the_previous_install_and_reports_the_error() {
        let (root, preserve, prefix) = sandbox();
        std::fs::create_dir_all(prefix.join("bin")).expect("bin dir");
        let previous = prefix.join("bin/prime-agent");
        std::fs::write(&previous, "#!/bin/sh\necho 9.9.7-continuous.0000001\n")
            .expect("previous launcher");
        make_executable(&previous);

        let failure = run_installer_from(
            &serve("#!/bin/sh\necho 'install-rust.sh: the artifact download failed' >&2\nexit 3\n"),
            &prefix,
            None,
            InstallerOutput::Capture,
        )
        .await
        .expect_err("the failing script fails the update");
        assert!(
            failure.message.contains("the artifact download failed"),
            "the failure carries the script's own die message: {}",
            failure.message
        );
        assert!(failure.message.contains("code 3"), "{}", failure.message);
        let version = launcher_version(&prefix).await;
        assert_eq!(version.as_deref(), Some("9.9.7-continuous.0000001"));
        preserve.assert_untouched();
        drop(root);
    }

    #[tokio::test]
    async fn an_unfetchable_script_fails_without_installing() {
        let (_root, _preserve, prefix) = sandbox();
        let failure = run_installer_from(
            "http://127.0.0.1:9/install-rust.sh",
            &prefix,
            None,
            InstallerOutput::Capture,
        )
        .await
        .expect_err("the unreachable URL fails the update");
        assert!(
            failure.message.contains("could not download the installer"),
            "the failure names the fetch: {}",
            failure.message
        );
        assert!(
            !prefix.join("bin").exists(),
            "nothing landed from a failed fetch"
        );
    }

    #[cfg(unix)]
    fn unix_mode_is_executable(metadata: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }

    #[cfg(unix)]
    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        std::fs::set_permissions(path, permissions).expect("chmod");
    }
}
