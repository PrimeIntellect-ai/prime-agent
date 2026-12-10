//! The installer-takeover update funnel: `prime-agent update` and the TUI's
//! `/update` download the update channel's installer and run it — the
//! official domain endpoint for stable, the download base's
//! `install-beta.sh` for nightly; never a GitHub raw or workflow URL. The
//! script is the single source of truth for the whole move — it resolves
//! and downloads the latest build, uninstalls the TypeScript version,
//! publishes the payload, and never touches `~/.prime/agent` (the sessions
//! and configuration the products share). The command's contract is "fetch
//! from the official source, run it". This module only fetches and execs
//! the script, then reports what landed; every install/uninstall decision
//! stays in the script the installer-takeover lane owns, so the two
//! surfaces can never drift from it.

use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use super::release::update_user_agent;

/// `PRIME_AGENT_RUST_PREFIX`: the installer's own prefix knob (the launcher
/// probe reads the same value the script installs under).
pub const ENV_PREFIX: &str = "PRIME_AGENT_RUST_PREFIX";
/// `PRIME_AGENT_RUST_INSTALLER_URL`: the installer script URL override —
/// tests serve their own script, a pinned install can point elsewhere.
pub const ENV_INSTALLER_URL: &str = "PRIME_AGENT_RUST_INSTALLER_URL";
/// The installer's release-channel knob (`stable` | `beta`): the funnel
/// passes the requested channel, else the installed one.
pub const ENV_RELEASE_CHANNEL: &str = "PRIME_AGENT_RELEASE_CHANNEL";
/// The installer's download-base knob (the bucket holding the channel
/// manifests and release archives).
pub const ENV_DOWNLOAD_BASE_URL: &str = "PRIME_AGENT_DOWNLOAD_BASE_URL";
/// `install-rust.sh`'s `DOWNLOAD_BASE_URL_DEFAULT`: where the channel
/// manifests (`latest.json`, `beta.json`) are published.
pub const DEFAULT_DOWNLOAD_BASE_URL: &str = "https://pub-728493de92a943e2a9b2d17b4719f318.r2.dev";

/// The official domain's install endpoint — the stable channel's installer
/// source; never a GitHub raw or workflow URL (the override env var stays
/// for tests and pinned installs).
pub const OFFICIAL_INSTALLER_URL: &str = "https://app.primeintellect.ai/prime-agent/install.sh";
/// The nightly installer's file under the download base (the domain only
/// forwards `install.sh`, so nightly updates fetch it from the base).
pub const BETA_INSTALLER_FILE: &str = "install-beta.sh";

/// `install-rust.sh` as this build shipped it. The local operations
/// (`prime-agent update --rollback` and `--archive`) run this copy: they
/// need no network, and the script matches the layout this build was
/// installed with.
const BUNDLED_INSTALLER: &str = include_str!("../../../../install-rust.sh");

/// The payload binary's file name under `<prefix>/share/prime-agent`.
const PAYLOAD_BINARY: &str = if cfg!(windows) {
    "prime-agent.exe"
} else {
    "prime-agent"
};

/// The small-file budget for the script download (the script is a few KB;
/// a hung fetch must not hang the update).
const SCRIPT_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// The launcher `--version` probe budget (the same bound the release
/// probe uses; a hung launcher must not hang the report).
const LAUNCHER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The installer script URL for an installer channel (`stable` | `beta`):
/// `<download base>/install-beta.sh` for beta, the official domain's
/// install endpoint otherwise. `PRIME_AGENT_RUST_INSTALLER_URL` overrides
/// both — tests serve their own script, a pinned install can point
/// elsewhere.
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

/// The download base `--check` reads the channel manifest from: the
/// installer's own knob, else its default.
#[must_use]
pub fn download_base_url() -> String {
    std::env::var(ENV_DOWNLOAD_BASE_URL)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DOWNLOAD_BASE_URL.to_string())
}

/// The install prefix the launcher probe reads (`PRIME_AGENT_RUST_PREFIX`,
/// the installer's own `~/.local` default).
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

/// The target triple for one platform pair (`std::env::consts`' vocabulary:
/// the installer's own `uname -s`/`-m` mapping over the same four targets).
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

/// The target triple this machine's update would install.
///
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

/// The refusal `--check` prints for one platform pair: the machine plus the
/// full published matrix, so an unsupported machine sees exactly what the
/// channel builds (the same message install-rust.sh's uname arm dies with).
#[must_use]
pub fn no_build_message(os: &str, arch: &str) -> String {
    format!(
        "no rust build is published for {os} {arch} (the release channel \
         builds aarch64-apple-darwin, x86_64-apple-darwin, \
         aarch64-unknown-linux-gnu, x86_64-unknown-linux-gnu, and \
         x86_64-pc-windows-msvc)"
    )
}

/// The commit a running version's `-continuous.<sha>` stamp names — the
/// identity `--check` compares against the latest run's `head_sha`.
#[must_use]
pub fn running_commit(version: &str) -> Option<&str> {
    let (_, commit) = version.trim().rsplit_once("-continuous.")?;
    let hex =
        (7..=40).contains(&commit.len()) && commit.bytes().all(|byte| byte.is_ascii_hexdigit());
    hex.then_some(commit)
}

/// Where the installer's output goes while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerOutput {
    /// The CLI's run: the installer's own progress streams to the user's terminal.
    Inherit,
    /// The TUI's run: the output is captured (the live frame stays intact)
    /// and the failure tail becomes the message; the run is detached from
    /// the terminal (it can never prompt).
    Capture,
}

/// What a completed installer run landed: the new build's version line, when the probe found one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub version: Option<String>,
}

/// Why an update run failed: the actionable message the surfaces print
/// (the CLI as its `Error:` line, the TUI as the error row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateFailure {
    pub message: String,
}

/// Run the takeover update with the environment's knobs (the install
/// prefix and the channel's script URL): the composition root's entry.
/// `channel` is the requested release channel (`stable` | `beta`); `None`
/// keeps the installed one.
///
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

/// Run the takeover update from one explicit script URL and install
/// prefix: platform preflight, fetch the branch's installer script, and
/// exec it with the environment passed through (the installer's own
/// `PRIME_AGENT_RUST_*` knobs ride the process environment; the script
/// owns download, the TypeScript uninstall, the publish, and the
/// `~/.prime/agent` preserve). On success the
/// launcher's `--version` answers the new version; on failure the
/// previous install is kept (the script's own rollback covers a
/// mid-publish crash).
///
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

/// Run the bundled `install-rust.sh` with `args` (`--rollback`, or `--archive
/// <path>`) against the install under `prefix`. On success the version is
/// the one the published payload's install marker records — except on the
/// Windows payload handoff, where the caller IS the locked payload: the
/// child is spawned detached and no version is read (the installer's own
/// streamed output carries the outcome).
///
/// # Errors
/// Returns the failure message when the script cannot be written or run,
/// or exits nonzero (its own message already streamed to the terminal).
pub async fn run_bundled_installer(
    prefix: &Path,
    args: &[&std::ffi::OsStr],
) -> std::result::Result<Installed, UpdateFailure> {
    // `mut` serves the Windows handoff's post-pre-flight rewind; the
    // unix path only ever borrows the handle.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let (script, mut handle) =
        write_script(BUNDLED_INSTALLER.as_bytes()).map_err(|error| UpdateFailure {
            message: format!("could not write the bundled installer: {error:#}"),
        })?;
    #[cfg(windows)]
    if caller_owns_payload(prefix) {
        // THE HANDOFF (Windows rename rule): this process's image sits inside
        // <prefix>/share/prime-agent and Windows refuses to rename a directory
        // that contains a running image, so the script's publish step can only
        // succeed after this process exits. The child is spawned without
        // waiting and inherits the terminal, so the installer's own steps and
        // error messages still print there. The script rides the child's stdin
        // (`bash -s --`, the curl|sh one-liner's own invocation form), so the
        // temp file's name is removed the moment the child holds its handle —
        // nothing of this run outlives the process, not even on a failed
        // spawn (std opens with FILE_SHARE_DELETE; a failure leaves nobody
        // reading and the removal is the same). The caller returns
        // immediately; the outcome rides the installer's own output.
        // The local-mode pre-flight (the exact-equivalence source): the
        // rollback's generations record rides the script's OWN prefix
        // spelling (cygpath + physical_path), and the archive's checks
        // (name, tar, payload, the version the packaged package.json
        // reports) are the script's staged run's own — no native mirror
        // can answer either faithfully, so the script itself answers, in
        // its PRIME_AGENT_ROLLBACK_CHECK / PRIME_AGENT_ARCHIVE_CHECK
        // modes, synchronously. Neither mode claims the lock or renames
        // the live tree (the rollback check only reads; the archive
        // check's extraction rides a temporary stage swept on its own
        // exit), so waiting never fights this process's locked image,
        // and the refusal they print is the one the handed-off run
        // would die with — the caller exits with the real status, and
        // only the publication itself stays async (the platform-
        // inherent residue).
        if let Err(error) = local_mode_preflight(&handle, prefix, args).await {
            let _ = std::fs::remove_file(&script);
            return Err(error);
        }
        // The pre-flight child read the script to EOF through its own
        // descriptor — a clone shares this handle's file position, so the
        // real child must start from the first byte again.
        handle.seek(SeekFrom::Start(0)).map_err(|error| {
            let _ = std::fs::remove_file(&script);
            UpdateFailure {
                message: format!("could not run the installer: {error}"),
            }
        })?;
        let shell = trusted_shell().inspect_err(|_| {
            let _ = std::fs::remove_file(&script);
        })?;
        let mut command = installer_child(
            &shell,
            prefix,
            None,
            pa_types::platform::agent_dir().as_deref(),
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&script);
        })?;
        command
            .arg("-s")
            .arg("--")
            .args(args)
            .stdin(std::process::Stdio::from(handle));
        // THE PROCESS-CONTROL WALL (the in-house detached-spawn wrapper:
        // CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW,
        // the product's own detached-survives-parent mapping): a console-
        // attached child dies with the caller's terminal close (the
        // CTRL_CLOSE broadcast) — mid-publish, exactly when the handoff
        // exists to let it finish — and Ctrl+C at the caller's terminal
        // must not reach the installer either. The inherited stdio
        // handles keep the installer's own steps printing to the
        // caller's window for as long as that window lives.
        crate::platform::process::set_new_process_group(command.as_std_mut());
        // THE PARENT EXIT: the payload unlock this whole handoff exists
        // for happens only when THIS process dies — the child gets the
        // pid and the script's head waits for it (bounded) before any
        // step touches the payload, so the release-before-publish
        // ordering is explicit instead of a spawn-timing coincidence.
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

/// The install prefix of an installer-owned binary: `exe` is
/// `<prefix>/share/prime-agent/prime-agent` (`prime-agent.exe` on Windows)
/// and that payload carries the installer's marker. `None` for any other
/// binary (a managed release, a development build).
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

/// The install prefix of the running binary when the installer owns it
/// (`<prefix>/share/prime-agent/prime-agent` in a marked payload).
#[must_use]
pub fn running_installer_prefix() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Windows answers the module path already absolute; its canonical form
    // is the \\?\ verbatim spelling, which the installer cannot take as a
    // prefix.
    #[cfg(not(windows))]
    let exe = exe.canonicalize().ok()?;
    installer_prefix_of(&exe)
}

/// True when this process's own image is the payload binary of `prefix`
/// (`<prefix>/share/prime-agent/prime-agent.exe` with the install marker):
/// the Windows rename rule — a running image locks its directory, so an
/// installer child can only publish this payload after this process exits.
/// On unix a rename never fights a running image, so the answer is false.
#[must_use]
pub fn caller_owns_payload(prefix: &Path) -> bool {
    #[cfg(not(windows))]
    {
        let _ = prefix;
        false
    }
    #[cfg(windows)]
    {
        // The same helper the CLI read its prefix from: both sides then
        // spell the path identically (canonicalizing here would answer
        // the \\?\ verbatim form the prefix never equals).
        running_installer_prefix().is_some_and(|self_prefix| self_prefix == prefix)
    }
}

/// The synchronous local-mode pre-flight for the Windows handoff: run the
/// bundled installer ITSELF in its check mode — `PRIME_AGENT_ROLLBACK_CHECK`
/// or `PRIME_AGENT_ARCHIVE_CHECK` by the requested mode — and fail with the
/// script's own refusal when the operation cannot run. Neither mode ever
/// claims the publication lock or renames the live tree — the rollback
/// check only reads, and the archive check's extraction lives in a
/// temporary stage swept on its own exit — so waiting never fights the
/// locked image; and the answer is the script's OWN scan, the exact
/// equivalence the caller's exit code needs (once handed off, the
/// outcome can no longer be this process's exit status).
///
/// # Errors
/// Returns the pre-flight's captured refusal tail or the spawn failure.
#[cfg(windows)]
async fn local_mode_preflight(
    script: &std::fs::File,
    prefix: &Path,
    args: &[&std::ffi::OsStr],
) -> std::result::Result<(), UpdateFailure> {
    let shell = trusted_shell()?;
    let mut command = installer_child(
        &shell,
        prefix,
        None,
        pa_types::platform::agent_dir().as_deref(),
    )?;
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

/// Flatten an install marker's ps1-era encodings to plain bytes: strip a
/// leading UTF-8 or UTF-16 BOM, then drop the NULs (UTF-16's interleave;
/// this script's own ASCII markers contain none). UTF-16BE text loses its
/// byte pairing, but the marker content is ASCII, so both UTF-16 orders
/// read back as the same ASCII bytes.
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

/// The installed payload's version, read from the install marker's
/// "version <v>" line — through the same encoding normalization as
/// [`installed_channel`]: a ps1-written marker can be UTF-16 or
/// BOM-prefixed, and the version line of an encoded marker must read too.
fn installed_version(prefix: &Path) -> Option<String> {
    let bytes = std::fs::read(prefix.join("share/prime-agent/.prime-agent-install")).ok()?;
    let normalized = normalize_marker_bytes(&bytes).into_owned();
    let marker = String::from_utf8_lossy(&normalized);
    let version = marker.lines().nth(1)?.strip_prefix("version ")?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// The installed payload's channel, read from the install marker (the
/// installer's own `.prime-agent-install` under the prefix's share dir;
/// its first line is "channel <name>"). `None` when the marker is absent
/// (a pre-marker install or a foreign tree) or carries no known channel —
/// the update then rides the fetched script's own default.
#[must_use]
pub fn installed_channel(prefix: &Path) -> Option<&'static str> {
    // The marker read mirrors install-rust.sh's marker_text: install.ps1's
    // Set-Content follows $PSDefaultParameterValues['*:Encoding'], so a
    // ps1-published live marker can be UTF-16 (NUL-interleaved, and its
    // BOM is not valid UTF-8, failing the whole read) or BOM-prefixed.
    // Flattening the NULs and stripping a leading BOM keeps the exact
    // prefix check working for this script's own ASCII writes and for the
    // ps1-written ones alike (a plain marker passes through untouched).
    let bytes = std::fs::read(prefix.join("share/prime-agent/.prime-agent-install")).ok()?;
    let bytes = normalize_marker_bytes(&bytes);
    let marker = String::from_utf8_lossy(&bytes);
    // The marker's first line must be the installer's OWN write shape —
    // "install-rust.sh channel <name>" — the exact prefix is the ownership
    // proof, so a foreign marker never steers the update onto a channel.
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

/// Fetch the installer script into a per-run temp file (the small-file
/// budget; the file is the exact bytes the branch serves) — the path with
/// the held handle [`write_script`] created it through.
///
/// # Errors
/// Returns an error when the request fails, answers a non-success status,
/// or the body cannot be read or written.
async fn fetch_script(url: &str) -> Result<(PathBuf, std::fs::File)> {
    // The script runs with this user's credentials: a plaintext fetch would
    // hand the run to anyone on the path.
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

/// Write installer script bytes to a per-run temp file, created fresh
/// under an unguessable name and returned together with the OPEN HANDLE
/// the bytes were written through. The temp directory is writable by
/// every process of this user (and, under a permissive umask, by every
/// local user), so a script the child later re-opens BY NAME could be
/// swapped between this write and the run — executing the swap with the
/// credentials this funnel is hardened to guard. The handle is therefore
/// the only thing every consumer hands to the child (as its stdin, the
/// `curl|sh` one-liner's own invocation form): the bytes that run are
/// the bytes written here, and the name only serves the post-run
/// cleanup.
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
        // Owner-only: the default umask would leave the shared temp
        // directory's other users a write window into the file the
        // child is about to run.
        options.mode(0o600);
    }
    let mut script_file = options
        .open(&script)
        .with_context(|| format!("create {}", script.display()))?;
    script_file
        .write_all(bytes)
        .with_context(|| format!("write {}", script.display()))?;
    // Every consumer hands a clone of this handle to the child as its
    // stdin, and a clone shares the file position: start them all from
    // the first byte.
    script_file
        .seek(SeekFrom::Start(0))
        .with_context(|| format!("rewind {}", script.display()))?;
    Ok((script, script_file))
}

/// The trusted interpreter for the installer child (the `curl|sh`
/// one-liner's own): the absolute /bin/sh on unix — never PATH-resolved,
/// so a poisoned `PATH` cannot substitute the interpreter that runs the
/// installer with the inherited credentials.
#[cfg(not(windows))]
fn trusted_shell() -> PathBuf {
    PathBuf::from("/bin/sh")
}

/// On Windows the kernel shell default's TRUSTED Git Bash roots -
/// hardcoded install-dir literals, never PATH and never `where bash.exe`
/// (the `get_shell_config` fallback that serves the kernel shell would
/// let a repo-controlled `PATH` place the interpreter that receives the
/// inherited `GITHUB_TOKEN`; the funnel must not use it).
///
/// # Errors
/// Returns the failure when no trusted Git Bash root exists.
#[cfg(windows)]
fn trusted_shell() -> std::result::Result<std::path::PathBuf, UpdateFailure> {
    crate::platform::shell::default_kernel_bash_shell()
        .map(std::path::PathBuf::from)
        .ok_or_else(|| UpdateFailure {
            // No shellPath guidance here: the funnel, like its unix side
            // (the hardcoded /bin/sh), resolves only the trusted roots -
            // the settings key serves the kernel shell, not this privileged
            // execution (the promise would lie).
            message: "could not run the installer: no Git Bash found at \
                  the trusted install roots \
                  (C:\\Program Files\\Git\\bin\\bash.exe); install \
                  Git for Windows (https://git-scm.com/download/win) \
                  to update from this machine"
                .to_string(),
        })
}

/// The installer child's working directory: a private, persistent,
/// user-owned directory under the agent state dir.
///
/// Never the caller's cwd (an untrusted repository checkout can plant
/// the modules and config a child would execute), never the shared temp
/// directory (writable by every local user, and a hostile `TMPDIR` can
/// aim it anywhere), never the home directory itself (commonly
/// world-traversable, and a relative or absent `HOME` must not resolve
/// against the caller's cwd), and never a directory this run deletes:
/// the installer child spawns and waits on the restart CLI
/// (`update_flow/daemon_restart.rs`) from this cwd, so a swept per-run
/// directory would pull the ground out from under the still-running
/// child (the successor supervisor deliberately does not inherit this
/// cwd; it boots from the home directory). `<agent-dir>/update-cwd` satisfies all of it:
/// created `0700` (best effort on existing directories), then verified —
/// a real, absolute, owner-only directory owned by the current user, with
/// a symlinked or otherwise replaceable leaf or ancestor refused before
/// any child runs from it — and never removed.
fn installer_child_cwd(agent_dir: Option<&Path>) -> std::result::Result<PathBuf, UpdateFailure> {
    let failure = |message: String| UpdateFailure {
        message: format!("could not resolve a private installer working directory: {message}"),
    };
    let Some(agent_dir) = agent_dir else {
        return Err(failure(
            "no agent state directory resolves (no home directory)".to_string(),
        ));
    };
    if !agent_dir.is_absolute() {
        return Err(failure(format!(
            "the agent state directory {} is not absolute",
            agent_dir.display()
        )));
    }
    let cwd = agent_dir.join("update-cwd");
    // The product's own directories this call may create: the agent state
    // dir and, on a first run, its `~/.prime`-shaped parent — never a
    // missing prefix above them (those belong to the user or the system;
    // the ancestor verification refuses the run instead of tightening
    // them). Both are tightened after creation, because a
    // `create_dir_all` under umask 002 leaves them group-writable, which
    // that verification refuses.
    let mut created: Vec<PathBuf> = Vec::new();
    if let Some(agent_parent) = agent_dir.parent() {
        for candidate in [Some(agent_dir), Some(agent_parent)] {
            let Some(candidate) = candidate else { continue };
            if std::fs::symlink_metadata(candidate).is_err() {
                created.push(candidate.to_path_buf());
            }
        }
    }
    // Reject a non-directory leaf BEFORE creating or restricting
    // anything: `create_dir_all` and `restrict_dir` both follow symlinks,
    // so an `update-cwd` symlink standing in for a directory would have
    // its TARGET chmod'd to 0700 (stripping other users' access) before
    // the symlink check refused it.
    match std::fs::symlink_metadata(&cwd) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(failure(format!(
                "{} exists and is not a directory",
                cwd.display()
            )));
        }
        Ok(_) => {}
        Err(_) => {
            if let Err(error) = std::fs::create_dir_all(&cwd) {
                return Err(failure(format!(
                    "could not create {}: {error}",
                    cwd.display()
                )));
            }
        }
    }
    for path in &created {
        // Only a real directory is tightened: `restrict_dir` follows
        // symlinks, and nothing but the directory this call just created
        // may be chmod'd.
        if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            let _ = crate::platform::perms::restrict_dir(path);
        }
    }
    // A pre-existing agent state dir left loose by an earlier run is
    // tightened too — but only when it is a real directory: a symlinked
    // agent dir is never chmod'd through (its target is not ours to
    // change); the resolved-path verification below still guards where it
    // actually points.
    if std::fs::symlink_metadata(agent_dir).is_ok_and(|metadata| metadata.is_dir()) {
        let _ = crate::platform::perms::restrict_dir(agent_dir);
    }
    // Best effort on a directory an earlier run (or another tool) left
    // with looser bits, then verified: a directory this user does not
    // alone own is refused, never run from.
    crate::platform::perms::restrict_dir(&cwd)
        .map_err(|error| failure(format!("could not restrict {}: {error}", cwd.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(&cwd)
            .map_err(|error| failure(format!("could not stat {}: {error}", cwd.display())))?;
        if !metadata.is_dir()
            || metadata.uid() != crate::platform::process::current_user_id()
            || metadata.mode() & 0o777 != 0o700
        {
            return Err(failure(format!(
                "{} is not an owner-only directory owned by this user",
                cwd.display()
            )));
        }
        // The leaf alone is not enough: a group- or world-writable
        // ancestor (the agent state dir the umask-shaped create may have
        // left loose) lets another local user replace `update-cwd` after
        // these checks. Every ancestor of the RESOLVED path must belong
        // to this user or root and carry no group/world write bits, and
        // the resolved path itself is what the child runs from — a
        // symlink swapped into the lexical path after verification
        // cannot retarget it.
        return verify_private_ancestors(&cwd, &failure);
    }
    // The unix arm above always returns; non-unix builds (ACLs govern
    // access there) fall through to the plain pin.
    #[allow(unreachable_code)]
    Ok(cwd)
}

/// The ancestors of `path` (on the symlink-resolved path: the lexical
/// ancestors of a symlinked path are not the directories the path
/// resolves through) must each be a directory owned by the current user
/// or root with no group/world write bits — the secure-path shape. A
/// looser parent can replace the leaf after its own checks.
#[cfg(unix)]
fn verify_private_ancestors(
    path: &Path,
    failure: &dyn Fn(String) -> UpdateFailure,
) -> std::result::Result<PathBuf, UpdateFailure> {
    use std::os::unix::fs::MetadataExt;
    let resolved = std::fs::canonicalize(path)
        .map_err(|error| failure(format!("could not resolve {}: {error}", path.display())))?;
    let current = crate::platform::process::current_user_id();
    for ancestor in resolved.ancestors().skip(1) {
        let metadata = std::fs::symlink_metadata(ancestor)
            .map_err(|error| failure(format!("could not stat {}: {error}", ancestor.display())))?;
        if !metadata.is_dir() {
            return Err(failure(format!(
                "{} is not a directory",
                ancestor.display()
            )));
        }
        if metadata.uid() != current && metadata.uid() != 0 {
            return Err(failure(format!(
                "{} is owned by neither this user nor root",
                ancestor.display()
            )));
        }
        if metadata.mode() & 0o022 != 0 {
            return Err(failure(format!(
                "{} is group- or world-writable (tighten it, e.g. chmod g-w,o-w, and retry)",
                ancestor.display()
            )));
        }
    }
    Ok(resolved)
}

/// Build the installer's child command: [`trusted_shell`]'s interpreter
/// running from [`installer_child_cwd`]'s private persistent directory
/// (never the caller's cwd and never the shared temp directory), with the
/// installer's env knobs (the caller completes it with the
/// `-s --` form — the `curl|sh` one-liner's own — where the script rides
/// the child's stdin from the handle [`write_script`] returned and
/// `args` stay the child's positional parameters), so both wait modes
/// ([`execute_script`]) and the Windows handoff spawn this same command:
/// the install prefix riding the child's environment as the installer's
/// own knob, so the script publishes exactly where the probe looks —
/// every other `PRIME_AGENT_RUST_*` knob passes through untouched.
fn installer_child(
    shell: &Path,
    prefix: &Path,
    channel: Option<&'static str>,
    agent_dir: Option<&Path>,
) -> std::result::Result<tokio::process::Command, UpdateFailure> {
    let mut command = tokio::process::Command::new(shell);
    command.current_dir(installer_child_cwd(agent_dir)?);
    command.env(ENV_PREFIX, prefix);
    // The check knobs are the PRE-FLIGHT's alone: a user shell carrying
    // either would make the real run validate and exit without
    // publishing, so the shared builder strips both (the pre-flight sets
    // its own back after this).
    command.env_remove("PRIME_AGENT_ROLLBACK_CHECK");
    command.env_remove("PRIME_AGENT_ARCHIVE_CHECK");
    // The requested channel wins; otherwise the update stays on the channel
    // the install marker records (the fetched script's own default is the
    // stable render, so a beta install would silently switch channels).
    if let Some(channel) = channel.or_else(|| installed_channel(prefix)) {
        command.env(ENV_RELEASE_CHANNEL, channel);
    }
    Ok(command)
}

/// Exec the script and wait for it: [`trusted_shell`]'s interpreter
/// under [`installer_child`]'s env wiring, the `-s --` form with the
/// script riding the child's stdin from the handle [`write_script`]
/// returned (the shared temp directory can never swap the bytes under a
/// name — the handle IS what runs) and `args` as the child's positional
/// parameters. The script's own
/// die messages already streamed with [`InstallerOutput::Inherit`];
/// with [`InstallerOutput::Capture`] the tail becomes the failure
/// message.
///
/// # Errors
/// Returns the failure when the script cannot start or exits nonzero.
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
    let mut command = installer_child(
        &shell,
        prefix,
        channel,
        pa_types::platform::agent_dir().as_deref(),
    )?;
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
            // The TUI owns the terminal: no controlling tty, and the
            // child's stdin is the script itself — so the script cannot
            // open /dev/tty to prompt and never reads a terminal.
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

/// The last informative lines of a captured installer run (die messages go
/// to stderr; a silent failure falls back to stdout's last line).
fn output_tail(captured: &std::process::Output) -> Option<String> {
    let stderr = String::from_utf8_lossy(&captured.stderr);
    let mut last_stderr: Vec<String> = stderr
        .lines()
        .rev()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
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

/// The installed launcher's `--version` answer: the takeover layout's `bin/prime-agent` first, the
/// pre-takeover `bin/prime-agent-rust` second, and only answers stamped `-continuous.<commit>`
/// count (the TS product's launcher never matches).
async fn launcher_version(prefix: &Path) -> Option<String> {
    // The launcher names: the .cmd twin on Windows (the sh-script launcher
    // cannot be exec'd by CreateProcess; Rust runs .cmd through cmd.exe),
    // the sh launcher pair on unix (the pre-takeover name second).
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
    use super::*;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .map(Path::to_path_buf)
            .expect("worktree root")
    }

    /// The installer child runs from the private persistent directory
    /// under the agent state dir: created owner-only, owned by this user,
    /// reused across runs, and never the caller's cwd, the home directory
    /// itself, or the shared temp directory. A missing or non-absolute
    /// agent dir, or one another user controls, is refused — never run
    /// from.
    /// A private scratch root for the resolver's tests: the shared temp
    /// directory is world-writable, and the ancestor verification refuses
    /// it exactly like any other replaceable parent.
    #[cfg(unix)]
    fn private_scratch_dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;

        let home = pa_types::platform::home_dir().expect("the home directory resolves");
        let dir = tempfile::TempDir::new_in(home).expect("a private scratch root under home");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("tighten the scratch root");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_installer_child_runs_from_a_private_stable_directory() {
        use std::os::unix::fs::MetadataExt;

        let dir = private_scratch_dir();
        let agent = dir.path().join("agent");
        let pinned = installer_child_cwd(Some(&agent)).expect("resolve the installer cwd");
        // The pin is deterministic and under the agent state dir — the same
        // directory every run, whatever the caller's cwd is — and it is
        // the RESOLVED path (symlink-free), so a later swap of a lexical
        // symlink cannot retarget the child.
        assert_eq!(
            pinned,
            agent
                .join("update-cwd")
                .canonicalize()
                .expect("the canonical pin"),
            "the pinned cwd is the agent state dir's update-cwd subdirectory"
        );
        // The built command pins exactly the resolver's directory. The
        // agent dir is ISOLATED — a scratch dir under the test's own
        // home, never the machine's real state: the resolver creates and
        // restricts `<agent-dir>/update-cwd`, and a test must not write
        // into shared home state. It is passed explicitly (no process-env
        // override), so parallel funnel tests spawning their own installer
        // children never race a swapped global agent dir.
        let isolated = private_scratch_dir();
        let isolated_agent = isolated.path().join("agent");
        let command = installer_child(
            Path::new("/bin/sh"),
            Path::new("/opt/prime-agent"),
            None,
            Some(&isolated_agent),
        )
        .expect("the installer child builds");
        assert_eq!(
            command
                .as_std()
                .get_current_dir()
                .expect("the installer child pins a working directory"),
            &installer_child_cwd(Some(&isolated_agent)).expect("the isolated installer cwd")
        );
        let metadata = std::fs::symlink_metadata(&pinned).expect("stat the pinned cwd");
        assert!(metadata.is_dir(), "the pinned cwd is a real directory");
        assert_eq!(
            metadata.uid(),
            crate::platform::process::current_user_id(),
            "the pinned cwd is owned by the current user"
        );
        assert_eq!(
            metadata.mode() & 0o777,
            0o700,
            "the pinned cwd is owner-only"
        );
        // A repeated resolve reuses the same directory (nothing is swept:
        // the daemon restart inherits the cwd).
        assert_eq!(
            installer_child_cwd(Some(&agent)).expect("re-resolve"),
            pinned
        );
        // No agent dir (no home) is a clean refusal, never a fallback to
        // the caller's cwd, `/`, or the shared temp directory.
        let refused = installer_child_cwd(None).expect_err("no agent dir refuses");
        assert!(
            refused.message.contains("no agent state directory"),
            "the refusal: {}",
            refused.message
        );
        // A relative agent dir never resolves against the caller's cwd.
        assert!(
            installer_child_cwd(Some(Path::new("relative/agent"))).is_err(),
            "a relative agent dir is refused"
        );
    }

    /// An existing `update-cwd` symlink is refused BEFORE any permission
    /// change: `create_dir_all` and `restrict_dir` both follow symlinks,
    /// so chmod-first would strip the target directory's access for its
    /// other users and only then refuse.
    #[cfg(unix)]
    #[test]
    fn an_update_cwd_symlink_is_refused_without_touching_its_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_scratch_dir();
        let agent = dir.path().join("agent");
        let target = dir.path().join("shared-target");
        std::fs::create_dir_all(&target).expect("create the symlink target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("a shared, non-private mode");
        std::fs::create_dir_all(&agent).expect("create the agent dir");
        std::os::unix::fs::symlink(&target, agent.join("update-cwd"))
            .expect("plant the update-cwd symlink");
        let refused = installer_child_cwd(Some(&agent)).expect_err("a symlink is refused");
        assert!(
            refused.message.contains("is not a directory"),
            "the refusal: {}",
            refused.message
        );
        // The target keeps its shared mode: nothing chmod'd through the
        // symlink before the refusal.
        let mode = std::fs::symlink_metadata(&target)
            .expect("stat the target")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "the symlink target was not restricted");
    }

    /// A group- or world-writable ancestor is refused: another local user
    /// could replace `update-cwd` after the leaf's own checks.
    #[cfg(unix)]
    #[test]
    fn a_writable_ancestor_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_scratch_dir();
        let loose = dir.path().join("loose");
        std::fs::create_dir_all(loose.join("agent")).expect("create the agent dir");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777))
            .expect("a world-writable parent");
        let refused = installer_child_cwd(Some(&loose.join("agent")))
            .expect_err("a writable ancestor is refused");
        assert!(
            refused.message.contains("group- or world-writable"),
            "the refusal: {}",
            refused.message
        );
    }

    /// A first run creates the agent state dir and its parent under the
    /// process umask: every created ancestor is tightened to owner-only,
    /// not just the leaf (umask 002 would otherwise leave them
    /// group-writable and the ancestor verification would refuse).
    #[cfg(unix)]
    #[test]
    fn created_ancestors_are_tightened_not_just_the_leaf() {
        use std::os::unix::fs::MetadataExt;

        let dir = private_scratch_dir();
        // A first-run layout: neither `prime` nor `prime/agent` exists yet.
        let prime = dir.path().join("prime");
        let agent = prime.join("agent");
        let pinned = installer_child_cwd(Some(&agent)).expect("resolve the installer cwd");
        for path in [&prime, &agent, &pinned] {
            let mode = std::fs::symlink_metadata(path)
                .expect("stat the created ancestor")
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{} is owner-only", path.display());
        }
    }

    /// A missing prefix above the product's own directories is never
    /// tightened: the walk records at most the agent state dir and its
    /// `~/.prime`-shaped parent, so a deeper missing prefix keeps the
    /// umask shape a plain `create_dir_all` gives it (the ancestor
    /// verification refuses a loose one instead of chmod'ing it).
    #[cfg(unix)]
    #[test]
    fn a_missing_prefix_above_the_product_directories_is_never_tightened() {
        use std::os::unix::fs::MetadataExt;

        let dir = private_scratch_dir();
        // The control: what a plain create gives under this umask.
        let control = dir.path().join("control");
        std::fs::create_dir_all(&control).expect("create the control dir");
        let control_mode = std::fs::symlink_metadata(&control)
            .expect("stat the control")
            .mode()
            & 0o777;
        // A missing prefix above the product's own two directories.
        let agent = dir
            .path()
            .join("missing-prefix")
            .join("prime")
            .join("agent");
        let result = installer_child_cwd(Some(&agent));
        let prime = dir.path().join("missing-prefix").join("prime");
        if control_mode & 0o022 != 0 {
            let refused = result.expect_err("a writable missing prefix is refused");
            assert!(
                refused.message.contains("group- or world-writable"),
                "the refusal: {}",
                refused.message
            );
            let prefix_mode = std::fs::symlink_metadata(dir.path().join("missing-prefix"))
                .expect("stat the missing prefix")
                .mode()
                & 0o777;
            assert_eq!(
                prefix_mode, control_mode,
                "the missing prefix was tightened: {prefix_mode:o} vs {control_mode:o}"
            );
            return;
        }
        let pinned = result.expect("resolve the installer cwd");
        // The product's own directories are owner-only...
        for path in [&prime, &pinned] {
            let mode = std::fs::symlink_metadata(path)
                .expect("stat the created ancestor")
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{} is owner-only", path.display());
        }
        // ...while the missing prefix above them keeps its umask shape
        // (never tightened through the product's own directories).
        let prefix_mode = std::fs::symlink_metadata(dir.path().join("missing-prefix"))
            .expect("stat the missing prefix")
            .mode()
            & 0o777;
        assert_eq!(
            prefix_mode, control_mode,
            "the missing prefix was tightened: {prefix_mode:o} vs {control_mode:o}"
        );
    }

    /// A symlinked agent dir is never restricted through: its target keeps
    /// its mode, and the child runs from the RESOLVED path (the canonical
    /// pin), so a later swap of the lexical symlink cannot retarget it.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_agent_dir_is_never_restricted_through() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_scratch_dir();
        let target = dir.path().join("real-agent");
        std::fs::create_dir_all(&target).expect("create the symlink target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
            .expect("a shared, non-private mode");
        let agent = dir.path().join("linked-agent");
        std::os::unix::fs::symlink(&target, &agent).expect("plant the agent-dir symlink");
        let pinned = installer_child_cwd(Some(&agent)).expect("the resolved cwd");
        assert!(
            pinned.starts_with(target.canonicalize().expect("canonical target")),
            "the child runs from the resolved target: {}",
            pinned.display()
        );
        let mode = std::fs::symlink_metadata(&target)
            .expect("stat the target")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o755,
            "the symlinked agent dir's target was not restricted"
        );
    }

    /// A module planted in the SHARED temp directory cannot reach a
    /// python running from the private installer cwd: the child's
    /// `sys.path` cwd entry resolves inside the owner-only directory,
    /// not the shared one the attacker can write.
    #[cfg(unix)]
    #[test]
    fn the_stable_cwd_shields_python_from_the_shared_temp_directory() {
        struct ProbeGuard(PathBuf);
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        // Plant the probe directly in the shared temp ROOT with a name no
        // real package uses: a file in a fresh subdirectory would prove
        // nothing, because python never looks there.
        let module = format!("pa_hijack_probe_{}", uuid::Uuid::now_v7().simple());
        let planted = std::env::temp_dir().join(format!("{module}.py"));
        std::fs::write(&planted, b"import sys; sys.exit(9)\n")
            .expect("plant the shadowing module in the shared temp root");
        let _guard = ProbeGuard(planted);
        let agent = private_scratch_dir();
        let cwd = installer_child_cwd(Some(agent.path())).expect("resolve the installer cwd");
        let run = |current_dir: &Path| {
            std::process::Command::new("python3")
                .arg("-B")
                .arg("-c")
                .arg(format!("import {module}"))
                .env("PYTHONPATH", "")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .current_dir(current_dir)
                .output()
                .map(|output| output.status.code())
                .ok()
                .flatten()
        };
        // Control: the probe IS importable when the cwd is the shared temp
        // root itself (the pre-fix exposure).
        if let Some(code) = run(std::env::temp_dir().as_path()) {
            assert_eq!(
                code, 9,
                "the control run from the shared temp root must execute the planted module"
            );
        }
        // Shield: the same probe must not be importable from the stable cwd.
        if let Some(code) = run(&cwd) {
            assert_ne!(
                code, 9,
                "python from the stable cwd must not see the shared temp directory's modules"
            );
        }
    }

    #[test]
    fn install_rust_sh_runs_every_python_invocation_isolated() {
        let text = std::fs::read_to_string(repo_root().join("install-rust.sh"))
            .expect("read install-rust.sh");
        let mut invocations = 0;
        for (index, line) in text.lines().enumerate() {
            if !line.contains("\"$UVPY\"") {
                continue;
            }
            let interpreter_test =
                line.contains("[ -z \"$UVPY\" ]") || line.contains("[ -n \"$UVPY\" ]");
            assert!(
                interpreter_test || line.contains("\"$UVPY\" -I"),
                "install-rust.sh line {} invokes \"$UVPY\" without -I: {line}",
                index + 1
            );
            if !interpreter_test {
                invocations += 1;
            }
        }
        assert!(
            invocations >= 8,
            "expected every $UVPY invocation to be counted (found {invocations})"
        );
    }

    /// Every uv invocation in the installer script passes `--no-config`,
    /// so no `uv.toml`/`pyproject.toml` discovered from the cwd (or its
    /// ancestors) can steer the interpreter resolution.
    #[test]
    fn install_rust_sh_passes_no_config_to_every_uv_invocation() {
        let text = std::fs::read_to_string(repo_root().join("install-rust.sh"))
            .expect("read install-rust.sh");
        let mut invocations = 0;
        for (index, line) in text.lines().enumerate() {
            if !line.contains("\"$uv_bin\"") {
                continue;
            }
            if line.contains("[ -n \"$uv_bin\" ]") || line.contains("[ -z \"$uv_bin\" ]") {
                continue;
            }
            invocations += 1;
            assert!(
                line.contains("--no-config"),
                "install-rust.sh line {} invokes \"$uv_bin\" without --no-config: {line}",
                index + 1
            );
        }
        assert!(
            invocations >= 3,
            "expected the uv resolution calls to be counted (found {invocations})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn isolated_python_ignores_a_planted_cwd_module() {
        let planted = std::env::temp_dir().join(format!(
            "prime-agent-update-hijack-{}.json-check",
            uuid::Uuid::now_v7().simple()
        ));
        std::fs::create_dir(&planted).expect("create the hijack cwd");
        std::fs::write(planted.join("json.py"), b"import sys; sys.exit(9)\n")
            .expect("plant the shadowing module");
        let probe = "import json; sys.exit(0 if json.__name__ == 'json' else 1)";
        let run = |isolated: bool| {
            let mut command = std::process::Command::new("python3");
            if isolated {
                command.arg("-I");
            }
            let output = command
                .arg("-c")
                .arg(format!("import sys; {probe}"))
                .current_dir(&planted)
                .output();
            match output {
                Ok(output) => Some(output.status.code()),
                Err(_) => None,
            }
        };
        if let Some(isolated_status) = run(true) {
            assert_eq!(
                isolated_status,
                Some(0),
                "isolated python ignores the planted module"
            );
            assert_eq!(
                run(false),
                Some(Some(9)),
                "the control run without -I executes the planted module"
            );
        }
        let _ = std::fs::remove_dir_all(&planted);
    }

    #[tokio::test]
    async fn an_insecure_installer_url_is_refused_before_any_request() {
        // A non-http scheme keeps the literal out of CodeQL's plaintext-URL
        // flow into the request; `update::tests` pins which URLs are insecure.
        let error = fetch_script("ftp://example.com/install.sh")
            .await
            .expect_err("an insecure installer URL is refused");
        assert_eq!(error.to_string(), super::super::INSECURE_UPDATE_URL_MESSAGE);
    }

    /// The platform map `prime-agent update --check` names on every
    /// supported platform pair (the same set install-rust.sh's uname case
    /// resolves): the Windows pair ships the MSVC target, and the refusal
    /// covers every other pair with the full matrix in the message.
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
        // The unsupported pairs refuse; the message names the machine and
        // the full matrix (the Windows build included, so a refused
        // Windows-adjacent machine sees the MSVC target it needs).
        assert_eq!(target_for("windows", "aarch64"), None);
        assert_eq!(target_for("freebsd", "x86_64"), None);
        let message = no_build_message("windows", "aarch64");
        assert!(message.contains("windows aarch64"), "{message}");
        assert!(message.contains("x86_64-pc-windows-msvc"), "{message}");
    }

    /// The ps1-era marker encodings read back as their ASCII content: a
    /// UTF-16 or BOM-prefixed live marker (install.ps1's Set-Content
    /// followed $`PSDefaultParameterValues`) keeps the installer-ownership
    /// gate working instead of sending a ps1-updated machine down the
    /// managed path.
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

    /// The installed-marker channel read: a beta install's update must
    /// stay on beta (the marker the installer writes at publish carries
    /// the channel), a stable or pre-marker install rides the script's
    /// own default, and a foreign marker is never treated as a channel.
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

    /// Only the payload binary of a marked installer tree is
    /// installer-owned; the marker's version line is the installed
    /// version.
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
        // A binary elsewhere in the tree, or a managed release, is not.
        assert_eq!(installer_prefix_of(&payload.join("other")), None);
        assert_eq!(
            installer_prefix_of(&prefix.join("releases/0.9.8/prime-agent")),
            None
        );
    }

    /// The handoff gate never opens on unix: a rename never fights a
    /// running image, so the local operations always wait for the
    /// installer — even a fully staged, marker-bearing payload prefix
    /// stays closed (the platform alone decides).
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

    /// The handoff gate opens only when the marker-bearing payload path
    /// IS this process's own image: the test binary never runs from a
    /// payload dir, so even a fully staged prefix stays closed on
    /// Windows — the true arm needs a real self-installed run (the e2e
    /// covers the wait path).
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

    /// Serve `body` over one plain HTTP request (the hermetic source the
    /// funnel fetches its mock installer from): bind an ephemeral loopback
    /// socket, answer the first request, return the URL the funnel uses.
    /// Unix only: its callers are the unix shell-installer tests.
    #[cfg(unix)]
    fn serve(body: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("local address");
        std::thread::spawn(move || {
            use std::io::Write as _;
            if let Ok((mut stream, _)) = listener.accept() {
                // Read the request head first: answering before the request is drained can
                // reset the connection mid-write (the client then reports a broken response).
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

    /// The sandboxed preserve fixture: a session file under a home the installer
    /// world shares, with its exact bytes snapshotted for the byte-identity assert.
    struct Preserve {
        // The byte-identity readers are the unix `assert_untouched`
        // checks; on other platforms the fixture only stages the file.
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

        /// Unix only: the update-flow tests that read the snapshot sit behind the unix gate.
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

    /// The mock installer the funnel downloads in the tests: it installs a launcher
    /// that answers a stamped `--version`, exactly the takeover's contract. Unix only.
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

    /// The pre-takeover installer: the launcher carries the legacy `prime-agent-rust`
    /// name the probe still accepts. Unix only: same sh-script class as [`MOCK_INSTALLER`].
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

    /// The funnel URL follows the channel: stable fetches the official
    /// domain's install endpoint, nightly (beta) fetches `install-beta.sh`
    /// from the download base (the domain forwards only `install.sh`), and
    /// the override pins both.
    #[test]
    fn the_installer_url_follows_the_channel() {
        // The knobs are SAVED and RESTORED around the probe: the env is
        // process-global, so a pinned value in the surrounding
        // environment must survive it.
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
        // The Windows pair ships the MSVC build (the release channel's
        // fifth target since the windows ship).
        assert_eq!(
            target_for("windows", "x86_64"),
            Some("x86_64-pc-windows-msvc")
        );
        // Windows ARM64 (the only unsupported Windows shape) and every
        // other OS refuse.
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

    /// The requested channel (an explicit flag or the saved setting) wins
    /// over the install marker; without one the marker's channel rides.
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
