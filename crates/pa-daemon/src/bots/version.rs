//! The bot runs the exact prime-agent version of the Mac that owns it.
//!
//! [`INSTALL_SCRIPT`] installs that release in the guest from the GitHub release
//! Linux tarball, verified against the release `SHA256SUMS`. A build with no
//! published release (a dev build) installs a linux-x64 tarball of its own
//! build instead: [`TARBALL_OVERRIDE_ENV`], or the tarball `make bot-tarball`
//! puts next to the binary. The manager uploads it over the gateway transfer
//! endpoint, straight to the guest's durable tarball path; the exec stdin is
//! the fallback.

use std::path::PathBuf;

use anyhow::{Context, Result};

/// A local Linux release tarball to install instead of the published release.
pub const TARBALL_OVERRIDE_ENV: &str = "PRIME_AGENT_BOT_TARBALL";

/// The exit code [`INSTALL_SCRIPT`] returns when the release is not published.
pub const UNPUBLISHED_EXIT_CODE: i32 = 3;

/// The exit code [`INSTALL_SCRIPT`] returns when the local tarball is another version.
pub const TARBALL_VERSION_EXIT_CODE: i32 = 4;

/// The exit code [`INSTALL_SCRIPT`] returns when the installed build has no
/// bot guest side (`prime-agent relay --probe` fails).
pub const NO_GUEST_EXIT_CODE: i32 = 5;
/// The stdin tarball could not be restored into the guest's durable
/// copy (a lost stream), and the install needs it.
pub const TARBALL_RESTORE_EXIT_CODE: i32 = 6;
/// The install's own busy re-check refused the daemon stop: the guest
/// started work (or stopped answering) while the install ran.
pub const INSTALL_BUSY_EXIT_CODE: i32 = 7;

/// The product version of this binary (the version the daemon hello reports).
#[must_use]
pub fn local_version() -> &'static str {
    crate::protocol::app_version()
}

/// Where the guest gets the release from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseSource {
    /// The GitHub release of this version.
    Published,
    /// A local tarball, uploaded through the exec stdin.
    LocalTarball(PathBuf),
}

impl ReleaseSource {
    /// [`TARBALL_OVERRIDE_ENV`] when set, else [`tarball_name`] next to this
    /// binary when it exists, else the published release.
    #[must_use]
    pub fn resolve() -> Self {
        if let Some(path) = std::env::var_os(TARBALL_OVERRIDE_ENV).filter(|path| !path.is_empty()) {
            return Self::LocalTarball(PathBuf::from(path));
        }
        std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join(tarball_name(local_version()))))
            .filter(|path| path.is_file())
            .map_or(Self::Published, Self::LocalTarball)
    }
}

/// The linux-x64 release tarball name of `version`.
#[must_use]
pub fn tarball_name(version: &str) -> String {
    format!("prime-agent-{version}-linux-x64.tar.gz")
}

/// Checks the guest still holds an intact tarball copy
/// (`$PA_GUEST_TARBALL`, `$PA_TARBALL_SHA256`): the digest catches a copy
/// a checkpoint restore truncated, not only a missing one.
pub const TARBALL_CHECK_SCRIPT: &str =
    r#"echo "$PA_TARBALL_SHA256  $PA_GUEST_TARBALL" | sha256sum -c - >/dev/null 2>&1"#;

/// Makes the guest's durable tarball directory, so an upload straight
/// into it lands (the gateway writes files, not directories).
pub const TARBALL_DIR_SCRIPT: &str = r#"mkdir -p "$PA_TARBALL_DIR""#;

/// Copies a local tarball from this process's stdin to the guest's
/// durable copy (`$PA_TARBALL_BYTES` bytes → `$PA_GUEST_TARBALL`),
/// verifying the digest (`$PA_TARBALL_SHA256`). The repair path for a
/// RUNNING bot's missing archive: it never touches the installation,
/// which the install's daemon stop would interrupt.
pub const TARBALL_RESTORE_SCRIPT: &str = r#"mkdir -p "$(dirname "$PA_GUEST_TARBALL")" && head -c "$PA_TARBALL_BYTES" > "$PA_GUEST_TARBALL" && echo "$PA_TARBALL_SHA256  $PA_GUEST_TARBALL" | sha256sum -c - >/dev/null"#;

/// Where [`INSTALL_SCRIPT`] keeps a local tarball inside the guest, so a
/// bot that spawns bots can install the same build into its children.
pub const GUEST_TARBALL_DIR: &str = "/root/.prime-agent-bot-tarball";

/// The tarball a bot's own daemon installs its children from, when this
/// machine installs from a local tarball.
#[must_use]
pub fn guest_tarball_path(version: &str) -> String {
    format!("{GUEST_TARBALL_DIR}/{}", tarball_name(version))
}

/// One install run: the script env and the local tarball, if any.
#[derive(Debug, Clone)]
pub struct Install {
    pub env: Vec<(String, String)>,
    /// The local tarball. The manager uploads it over the gateway transfer
    /// endpoint, straight to the guest's durable tarball path, or writes it
    /// to the exec stream when that fails.
    pub tarball: Option<Vec<u8>>,
}

impl Install {
    /// Prepare the install of `version` from `source`.
    ///
    /// # Errors
    /// Returns an error when the local tarball cannot be read.
    pub fn prepare(version: &str, source: &ReleaseSource) -> Result<Self> {
        let mut env = vec![("PA_VERSION".to_string(), version.to_string())];
        let tarball = match source {
            ReleaseSource::Published => None,
            ReleaseSource::LocalTarball(path) => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("read {TARBALL_OVERRIDE_ENV}={}", path.display()))?;
                env.push(("PA_TARBALL_BYTES".into(), bytes.len().to_string()));
                env.push(("PA_TARBALL_SHA256".into(), super::sha256_hex(&bytes)));
                Some(bytes)
            }
        };
        Ok(Self { env, tarball })
    }
}

/// The message for an [`INSTALL_SCRIPT`] exit code that names a known
/// failure, `None` for any other exit code.
#[must_use]
pub fn install_failure(exit_code: i32, version: &str) -> Option<String> {
    let build_one = format!(
        "run `make bot-tarball` in this build's checkout, or set {TARBALL_OVERRIDE_ENV} \
         to a linux-x64 tarball of this build"
    );
    match exit_code {
        UNPUBLISHED_EXIT_CODE => Some(format!(
            "prime-agent {version} has no published Linux release, so a bot cannot run it. \
             Use a released build, or {build_one}."
        )),
        TARBALL_VERSION_EXIT_CODE => Some(format!(
            "the bot tarball is not prime-agent {version}: {build_one}."
        )),
        NO_GUEST_EXIT_CODE => Some(format!(
            "the bot's prime-agent {version} has no bot guest support. \
             Bots need a release that contains it; for this build, {build_one}."
        )),
        TARBALL_RESTORE_EXIT_CODE => Some(format!(
            "the local bot tarball could not be restored into the guest: {build_one}."
        )),
        _ => None,
    }
}

/// Prints the guest daemon's session state (its `get_state` reply data)
/// as one JSON line, read over the guest daemon's own socket. The
/// request rides the supervisor's `command` envelope (a bare command
/// line is refused), with the protocol the guest's own hello named
/// (falling back to this build's, `$BOT_PROTOCOL_NAME`/
/// `$BOT_PROTOCOL_VERSION`, when the hello carries none), and an
/// unsuccessful response fails the script instead of printing an empty
/// state. The refresh asks it before an upgrade: a guest mid-turn must
/// not be killed by the install, and a guest daemon that does not
/// answer or refuses the request makes the script fail, which reads as
/// busy — the refresh is left for the bot's next wake.
pub const GUEST_STATE_SCRIPT: &str = r#"python3 - "$BOT_DAEMON_SOCKET" "$BOT_SESSION" "$BOT_PROTOCOL_NAME" "$BOT_PROTOCOL_VERSION" <<'PY'
import json, os, socket, sys
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(20)
sock.connect(sys.argv[1])
stream = sock.makefile("rw")
# The guest's hello names the protocol its supervisor accepts: a guest
# waiting for an upgrade may speak another one than this build.
hello = json.loads(stream.readline())
protocol = hello.get("protocol") or {"name": sys.argv[3], "version": int(sys.argv[4])}
stream.write(json.dumps({
    "type": "command",
    "id": "bot-state-probe",
    "protocol": protocol,
    "command": {"type": "get_state", "activeSessionId": sys.argv[2]},
}) + "\n")
stream.flush()
for line in stream:
    frame = json.loads(line)
    if frame.get("type") == "response":
        if not frame.get("success"):
            sys.exit(1)
        print(json.dumps(frame.get("data") or {}))
        break
else:
    sys.exit(1)
PY"#;

/// Prints the guest's `prime-agent --version` when it has the bot guest
/// side and the tools the installer adds (Node.js with npm, and `gh`),
/// else nothing (the manager then installs). A guest whose install half
/// failed (prime-agent in place, a tool download not) reports nothing, so
/// the idempotent installer runs again.
pub const GUEST_VERSION_SCRIPT: &str = r#"export PATH="$HOME/.local/bin:$PATH"
command -v prime-agent >/dev/null 2>&1 && prime-agent relay --probe >/dev/null 2>&1 \
  && command -v node >/dev/null 2>&1 && command -v gh >/dev/null 2>&1 \
  && prime-agent --version || true
"#;

/// Installs the `$PA_VERSION` release in the guest and runs the
/// post-install checks. A local tarball arrives uploaded straight to the
/// guest's durable tarball path (`$PA_TARBALL_PATH`, where it stays for
/// nested spawns), or on this process's stdin; a published release
/// downloads from GitHub, verified against the release `SHA256SUMS`.
/// Either way the tarball is verified against `$PA_TARBALL_SHA256` (a
/// local one) and installed in place with the release's own
/// `install.sh --archive`, which writes the managed layout the
/// self-update reads, installs uv, and stops a daemon that runs another
/// version. The install fails when the build has no bot guest side. Its
/// `guest_tool` step installs the pinned tools the bot image lacks
/// (Node.js with npm, and the GitHub CLI).
///
/// The script is idempotent across [`super::manager::BotManager`]'s exec
/// retries: a rerun after a successful attempt (a recovered gateway
/// stream) finds the version in place and skips straight to the
/// post-install checks, and the durable tarball copy outlives every
/// attempt. Right before its daemon stop it re-checks the guest's own
/// busy state (through the env [`GUEST_STATE_SCRIPT`] uses, exiting
/// [`INSTALL_BUSY_EXIT_CODE`] when work runs): a turn that started
/// while the install uploaded or downloaded is never killed. The
/// version probe reports a mismatch when only the guest tools are
/// missing, so a guest can land here without a reinstall to run.
pub const INSTALL_SCRIPT: &str = r#"set -euo pipefail
export HOME="${HOME:-/root}"
export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:${PATH:-}"
durable="/root/.prime-agent-bot-tarball/prime-agent-${PA_VERSION}-linux-x64.tar.gz"
# A supplied local archive must be this version's build wherever the
# script accepts it: the durable path's name promises it, and a bot that
# spawns bots installs its children from it.
check_tarball_version() {
  tarball_version="$(tar -xOzf "$1" package.json \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["version"])')"
  if [ "$tarball_version" != "$PA_VERSION" ]; then
    echo "the bot tarball is prime-agent ${tarball_version}, not ${PA_VERSION}" >&2
    exit 4
  fi
}
# The stdin copy lands even when the version is already installed (the
# guest-tool-only rerun): the bytes ride this stream once, and a bot
# that spawns bots installs its children from the durable archive. Best
# effort there — a lost stream must not fail the post-install checks —
# but fatal below, where the install needs the tarball.
stdin_failed=""
if [ -z "${PA_TARBALL_PATH:-}" ] && [ -n "${PA_TARBALL_BYTES:-}" ]; then
  mkdir -p /root/.prime-agent-bot-tarball
  # Staged and verified before it replaces the durable copy: a broken
  # stream must not clobber the archive a good attempt left behind.
  if ! { head -c "$PA_TARBALL_BYTES" > "$durable.incoming" \
    && echo "${PA_TARBALL_SHA256}  $durable.incoming" | sha256sum -c - >/dev/null \
    && mv "$durable.incoming" "$durable"; }; then
    rm -f "$durable.incoming"
    stdin_failed=1
  fi
fi
# A retried install (a recovered gateway stream reruns this script through
# `exec_ready`) may have installed this version already; a guest that runs
# this version but lacks a guest tool also lands here, because the version
# probe folds the tools into its answer. In both cases only the checks at
# the end of this script remain — the acquisition below never runs
# against an installed guest, so a retry whose durable copy went missing
# still finishes clean.
if ! { command -v prime-agent >/dev/null 2>&1 \
  && [ "$(prime-agent --version 2>/dev/null)" = "$PA_VERSION" ]; }; then
  [ -z "$stdin_failed" ] || exit 6
  # A local build arrives as a tarball the daemon uploaded straight to
  # the durable path ($PA_TARBALL_PATH), or wrote to this process's
  # stdin (already copied to the durable path above); a published
  # release downloads from GitHub. A local tarball stays at the durable
  # path either way, so a partially run attempt leaves it for the next
  # one and a bot that spawns bots installs its children from it.
  tarball=""
  if [ -n "${PA_TARBALL_PATH:-}" ]; then
    test -f "$PA_TARBALL_PATH"
    echo "${PA_TARBALL_SHA256}  $PA_TARBALL_PATH" | sha256sum -c - >/dev/null
    tarball="$PA_TARBALL_PATH"
  elif [ -n "${PA_TARBALL_BYTES:-}" ]; then
    tarball="$durable"
  fi
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  cd "$work"
  if [ -n "$tarball" ]; then
    check_tarball_version "$tarball"
  else
    base="https://github.com/PrimeIntellect-ai/prime-agent/releases/download/v${PA_VERSION}"
    status="$(curl -sSL --retry 3 -o SHA256SUMS -w '%{http_code}' "$base/SHA256SUMS" || true)"
    if [ "$status" = 404 ]; then
      echo "prime-agent ${PA_VERSION} has no published linux-x64 release" >&2
      exit 3
    fi
    test "$status" = 200
    tarball="prime-agent-${PA_VERSION}-linux-x64.tar.gz"
    curl -fsSL --retry 3 -o "$tarball" "$base/$tarball"
    awk -v f="$tarball" '$2 == f || $2 == "*" f { print $1 "  " f }' SHA256SUMS > expected
    test -s expected
    sha256sum -c expected >/dev/null
  fi
  if command -v prime-agent >/dev/null 2>&1; then
    # A turn that started while this script uploaded or downloaded must
    # not be killed: ask the guest's own daemon once more, and refuse
    # only a positive busy answer. Every other outcome — no daemon
    # (a cold bootstrap, a stopped guest), no session, no answer —
    # proceeds: there is nothing proven to protect, and the refresh's
    # own probe already skip-closed the guests it could ask.
    if [ -n "${BOT_DAEMON_SOCKET:-}" ] && [ -n "${BOT_SESSION:-}" ]; then
      python3 - "$BOT_DAEMON_SOCKET" "$BOT_SESSION" "$BOT_PROTOCOL_NAME" "$BOT_PROTOCOL_VERSION" <<'PY'
import json, socket, sys
try:
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(20)
    sock.connect(sys.argv[1])
    stream = sock.makefile("rw")
    # The guest's hello names the protocol its supervisor accepts: a
    # guest waiting for an upgrade may speak another one than this
    # build.
    hello = json.loads(stream.readline())
    protocol = hello.get("protocol") or {"name": sys.argv[3], "version": int(sys.argv[4])}
    stream.write(json.dumps({
        "type": "command",
        "id": "bot-install-busy-check",
        "protocol": protocol,
        "command": {"type": "get_state", "activeSessionId": sys.argv[2]},
    }) + "\n")
    stream.flush()
    for line in stream:
        frame = json.loads(line)
        if frame.get("type") == "response":
            if not frame.get("success"):
                sys.exit(0)
            state = frame.get("data") or {}
            busy = any(state.get(flag) for flag in (
                "isStreaming", "isCompacting", "isBashRunning", "isRunningTools",
                "hasRunningSubagents", "hasRunningRlmChildren", "isSessionActive",
                "hasBackgroundKernelWork",
            )) or (state.get("sessionActions") or {}).get("queuedCount", 0) > 0
            sys.exit(7 if busy else 0)
except SystemExit:
    raise
except Exception:
    sys.exit(0)
sys.exit(0)
PY
    fi
    prime-agent shutdown --force >/dev/null 2>&1 || true
  fi
  tar -xzf "$tarball" install.sh
  sh ./install.sh --archive "$tarball" --force
fi
# The already-installed shortcut above never reaches the install's own
# version check, so a supplied local archive is checked here too.
if [ -n "${PA_TARBALL_PATH:-}" ]; then
  check_tarball_version "$PA_TARBALL_PATH"
elif [ -n "${PA_TARBALL_BYTES:-}" ] && [ -z "$stdin_failed" ]; then
  check_tarball_version "$durable"
fi
test "$(prime-agent --version)" = "$PA_VERSION"
if ! prime-agent relay --probe >/dev/null 2>&1; then
  echo "prime-agent ${PA_VERSION} has no bot guest support" >&2
  exit 5
fi
# Guest tools the bot image lacks: one pinned, checksummed tarball each,
# unpacked to /opt/<command> with its bin/ linked onto PATH. The bot image
# already carries both, so these are no-ops there.
guest_tool() { # guest_tool COMMAND URL SHA256
  command -v "$1" >/dev/null 2>&1 && return 0
  curl -fsSL --retry 3 -o "$1.tar.gz" "$2"
  echo "$3  $1.tar.gz" | sha256sum -c - >/dev/null
  mkdir -p "/opt/$1"
  tar -xzf "$1.tar.gz" -C "/opt/$1" --strip-components=1 --no-same-owner
  ln -sf "/opt/$1"/bin/* /usr/local/bin/
}
guest_tool node https://nodejs.org/dist/v22.23.5/node-v22.23.5-linux-x64.tar.gz \
  c54118104acc524633b5abe106bbf44a53126ec8b4e5fa105cb92b5d7de8a1a1
guest_tool gh https://github.com/cli/cli/releases/download/v2.105.0/gh_2.105.0_linux_amd64.tar.gz \
  79e7ab5db738c48777b696e374f8b428f0647debfb424f44d2f426370407fe2f
"#;
