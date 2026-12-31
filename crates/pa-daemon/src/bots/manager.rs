//! The bot lifecycle, after the prime-orbs dispatcher: labels plus a
//! deterministic idempotency key on every create; wake by resume, then the
//! running sandbox, then the newest durable checkpoint, then a cold boot;
//! pause with a checkpoint (checkpoint and delete when pause is refused);
//! delete everything the labels name. One async mutex per bot serializes it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use futures::stream::{self, StreamExt};
use pa_core::auth::{AuthCredential, AuthStorage, PRIME_INFERENCE_PROVIDER_ID};
use pa_core::cron::parse_iso_millis;
use serde_json::{json, Value};
use tokio::time::Instant;

use super::logins::{Logins, REFRESH_TICK};
use super::platform::{
    BotCheckpoint, BotCreate, BotPlatform, BotSandbox, ExecOutput, ExecRun, GuestCredentials,
    PlatformError, PlatformResult,
};
use super::registry::{BotRecord, BotRegistry, BotStatus};
use super::version::{self, Install, ReleaseSource};
use super::{
    bot_label, login_label, owner_label, resolve_bot_image, sha256_hex, BotSpec, BOT_IMAGE_ENV,
    BOT_LABEL, GITHUB_LABEL, LOGIN_LABEL_PREFIX,
};

/// Minutes between automatic filesystem checkpoints while a bot sandbox runs.
pub const BOT_CHECKPOINT_INTERVAL_MINUTES: u32 = 30;

/// Automatic filesystem checkpoints retained by the platform per running bot.
pub const BOT_CHECKPOINT_RETENTION: u32 = 2;

/// The budget for one wake, create, pause, or in-place refresh. The
/// CLI's whole-pass timeout is sized from it.
pub const OPERATION_BUDGET: Duration = Duration::from_mins(15);
/// The relay registration call's deadline.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(15);
/// Attempts for one platform call that answers 409, 429, 5xx, or a network
/// error: about 30 s of backoff, so a busy account's rate limit passes.
const RETRY_ATTEMPTS: u32 = 10;
/// How many bots the boot reconcile settles at once: the per-bot platform
/// calls run with small bounded concurrency instead of one at a time.
const BOOT_RECONCILE_BOTS_AT_ONCE: usize = 4;
/// How long one checkpoint restore may sit `Creating` (pending or
/// provisioning) before the sandbox is deleted and the next-older durable
/// checkpoint is tried: a single hung restore must not burn the whole wake
/// budget on one candidate. A cold image boot is never capped this short.
const CHECKPOINT_RESTORE_TIMEOUT: Duration = Duration::from_mins(3);
/// How long a resume the platform accepted but never finished may sit
/// `Paused` before the sandbox is traded for its verified durable
/// checkpoint, exactly like a resume the platform refused.
const RESUME_STUCK_TIMEOUT: Duration = Duration::from_mins(3);
/// How many checkpoints one wake tries to restore, newest first: the
/// per-restore timeout bounds the time, this bounds the platform calls.
const MAX_RESTORE_CANDIDATES: usize = 10;

/// The guest settings merge, run by the bootstrap script through the
/// `BOT_SETTINGS_PY` environment variable. It writes the owner's
/// `factory.enabled` and the bot's MCP servers into the guest
/// `settings.json`, and the bot's MCP connection records into
/// `mcp-connections.json`, each under the guest daemon's own `{file}.lock`
/// protocol (a `LockDir`-style empty directory, a stale one reclaimed) with
/// an atomic replace, so a concurrent update by the guest daemon is merged,
/// not overwritten by a stale snapshot.
pub(super) const GUEST_SETTINGS_PY: &str = r#"
import json, os, time


def locked_update(path, update):
    """Read-modify-write under the daemon's {file}.lock protocol."""
    lock = path + ".lock"
    os.makedirs(os.path.dirname(path), exist_ok=True)
    while True:
        try:
            os.mkdir(lock)
            break
        except FileExistsError:
            try:
                stale = time.time() - os.stat(lock).st_mtime > 10
            except OSError:
                stale = False
            if stale:
                try:
                    os.rmdir(lock)
                except OSError:
                    pass
            else:
                time.sleep(0.02)
    try:
        try:
            document = json.load(open(path))
        except (OSError, ValueError):
            document = None
        document = update(document)
        temp = path + ".tmp" + str(os.getpid())
        handle = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(handle, "w") as file:
            json.dump(document, file)
        os.replace(temp, path)
    finally:
        try:
            os.rmdir(lock)
        except OSError:
            pass


def settings_update(settings):
    if not isinstance(settings, dict):
        settings = {}
    settings.setdefault("factory", {})["enabled"] = os.environ["BOT_FACTORY_ENABLED"] == "true"
    if os.environ.get("BOT_MCP_SERVERS"):
        # A null (or non-object) mcpServers is normalized, not trusted:
        # setdefault would keep it and the update below would raise,
        # exiting the bootstrap before the daemon starts.
        mcp = settings.get("mcpServers")
        if not isinstance(mcp, dict):
            mcp = {}
            settings["mcpServers"] = mcp
        mcp.update(json.loads(os.environ["BOT_MCP_SERVERS"]))
    if os.environ.get("BOT_NESTED_JSON"):
        # This bot may spawn bots: the guest spawn gate opens. An explicit
        # non-object "bots" value is normalized, not trusted.
        bots = settings.get("bots")
        if not isinstance(bots, dict):
            bots = {}
            settings["bots"] = bots
        bots["enabled"] = True
    return settings


locked_update(os.path.join(os.environ["HOME"], ".prime/agent/settings.json"), settings_update)

if os.environ.get("BOT_NESTED_JSON"):
    # The nested-spawn context lands next to the guest registry, where the
    # daemon reads it fresh at every spawn. A temp file plus an atomic
    # replace keeps a crash from leaving a torn context behind.
    nested = os.path.join(os.environ["HOME"], ".prime/agent/bots/nested.json")
    os.makedirs(os.path.dirname(nested), exist_ok=True)
    temp = nested + ".tmp" + str(os.getpid())
    with open(temp, "w") as file:
        file.write(os.environ["BOT_NESTED_JSON"])
    os.replace(temp, nested)


def connections_update(store):
    if store is None:
        store = {"version": 1, "connections": {}}
    store.setdefault("connections", {}).update(json.loads(os.environ["BOT_MCP_CONNECTIONS"]))
    return store


if os.environ.get("BOT_MCP_CONNECTIONS"):
    locked_update(
        os.path.join(os.environ["HOME"], ".prime/agent/mcp-connections.json"), connections_update
    )
"#;

/// Writes the owner's `factory.enabled` into the guest settings, starts the
/// guest daemon when it is not up, then opens the bot session. It
/// reopens `BOT_SESSION_FILE`, or the file a marker on the guest disk names, so
/// a registry rebuilt from labels still finds the session. Prints the session ids as JSON.
/// It also writes a CA bundle that adds the platform root, sets the git
/// author, and with GitHub access (`GH_TOKEN` holds the placeholder) a git
/// credential that sends the placeholder, which the platform replaces.
const BOOTSTRAP_SCRIPT: &str = r#"set -euo pipefail
export HOME="${HOME:-/root}"
export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:${PATH:-}"
cd "$HOME"
mkdir -p "$(dirname "$PRIME_AGENT_DAEMON_SOCKET")"
# The guest daemon's idle self-pause configuration: written before the
# daemon starts and rewritten at every wake, so a resumed daemon reads
# its current sandbox id and settings.
python3 - <<'PY'
import json, os
path = os.environ["PRIME_AGENT_BOT_SELF_PAUSE"]
os.makedirs(os.path.dirname(path), exist_ok=True)
with open(path, "w") as file:
    json.dump({
        "botId": os.environ["PRIME_AGENT_BOT_ID"],
        "sandboxId": os.environ["PRIME_AGENT_BOT_SANDBOX_ID"],
        "relayUrl": os.environ.get("BOT_RELAY_URL", ""),
        "pauseUrl": os.environ.get("BOT_SELF_PAUSE_URL", ""),
        "idleMinutes": int(os.environ.get("BOT_SELF_PAUSE_MINUTES", "10")),
    }, file)
PY
if [ -n "${BOT_AUTH_JSON:-}" ]; then
  (umask 077; printf '%s' "$BOT_AUTH_JSON" >"$HOME/.prime/agent/auth.json")
fi
if [ -n "${BOT_PRIME_CONFIG:-}" ]; then
  # The prime CLI's config: the placeholder key only, which the sandbox
  # API header rule swaps for the real key outside the VM. The write is
  # unconditional, so a key a guest command stored there never survives
  # a wake.
  mkdir -p "$HOME/.prime"
  (umask 077; printf '%s' "$BOT_PRIME_CONFIG" >"$HOME/.prime/config.json")
  chmod 600 "$HOME/.prime/config.json"
fi
python3 -c "$BOT_SETTINGS_PY"
if [ -f "${PLATFORM_CA:-}" ]; then
  # The platform terminates TLS for the rule hosts (model APIs, GitHub, MCP
  # servers): every client in the bot must trust its root.
  cat /etc/ssl/certs/ca-certificates.crt "$PLATFORM_CA" >"$HOME/.prime-agent-ca.pem"
  export SSL_CERT_FILE="$HOME/.prime-agent-ca.pem" REQUESTS_CA_BUNDLE="$HOME/.prime-agent-ca.pem"
fi
if [ -n "${BOT_GIT_NAME:-}" ]; then
  git config --global user.name "$BOT_GIT_NAME"
  git config --global user.email "$BOT_GIT_EMAIL"
fi
if [ -n "${GH_TOKEN:-}" ]; then
  helper="$HOME/.prime-agent-git-credential"
  printf '#!/bin/sh\ntest "$1" = get || exit 0\necho username=x-access-token\necho password=%s\n' \
    "$GH_TOKEN" >"$helper"
  chmod 755 "$helper"
  git config --global --replace-all credential.https://github.com.helper "$helper"
  if [ -f "$HOME/.prime-agent-ca.pem" ]; then
    git config --global http.sslCAInfo "$HOME/.prime-agent-ca.pem"
  fi
fi
if ! python3 -c "$BOT_CLIENT" probe; then
  # `uv pip install <pkg>` in the bot's shell installs into its kernel venv.
  export VIRTUAL_ENV="$HOME/.prime/agent/kernel-venv"
  nohup setsid prime-agent --mode daemon --daemon-socket "$PRIME_AGENT_DAEMON_SOCKET" \
    </dev/null >>"$HOME/.prime-agent-bot.log" 2>&1 &
  for _ in $(seq 1 150); do
    python3 -c "$BOT_CLIENT" probe && break
    sleep 0.2
  done
fi
python3 -c "$BOT_CLIENT" create
"#;

/// A minimal client for the daemon's JSONL socket protocol.
pub(super) const BOT_CLIENT: &str = r#"import json, os, socket, sys
def connect():
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(60)
    sock.connect(os.environ["PRIME_AGENT_DAEMON_SOCKET"])
    stream = sock.makefile("rwb")
    frames = (json.loads(line) for line in stream if line.strip())
    hello = next(f for f in frames if f.get("type") == "daemon_hello")
    return stream, frames, hello
if sys.argv[1] == "probe":
    try:
        connect()
    except Exception:
        sys.exit(1)
    sys.exit(0)
stream, frames, hello = connect()
command = {"type": "create", "id": "bot-bootstrap", "name": os.environ["BOT_NAME"],
           "lifecycle": "resident", "config": json.loads(os.environ["BOT_CONFIG"])}
marker = os.path.join(os.environ["HOME"], ".prime-agent-bot-session")
session_file = os.environ.get("BOT_SESSION_FILE")
if not session_file and os.path.exists(marker):
    session_file = open(marker).read().strip()
if session_file and os.path.exists(session_file):
    command["sessionPath"] = session_file
    # A reopened session keeps its own model and thinking: the config's
    # are the spawn-time ones, and the session file pins every later
    # switch; an explicit create flag would override them.
    for key in ("provider", "model", "thinking"):
        command["config"].pop(key, None)
envelope = {"type": "command", "id": "bot-bootstrap", "protocol": hello["protocol"],
            "clientId": "bot-bootstrap", "command": command}
stream.write((json.dumps(envelope) + "\n").encode())
stream.flush()
reply = next(f for f in frames if f.get("type") == "response" and f.get("id") == "bot-bootstrap")
if not reply.get("success"):
    sys.exit("create failed: %s" % reply.get("error"))
data = reply.get("data") or {}
if data.get("sessionFile"):
    with open(marker, "w") as out:
        out.write(data["sessionFile"])
print(json.dumps({"activeSessionId": data.get("activeSessionId") or data.get("id"),
                  "sessionFile": data.get("sessionFile")}))
"#;

/// Writes a running bot's nested-spawn settings: the nested context next
/// to the guest registry, the guest spawn gate, and the Prime Inference
/// placeholder record (merged, keeping the guest's other records).
pub(super) const ALLOW_SPAWNS_SCRIPT: &str = r#"set -euo pipefail
export HOME="${HOME:-/root}"
python3 - <<'PY'
import json, os, time


def locked_update(path, update):
    """Read-modify-write under the daemon's {file}.lock protocol."""
    lock = path + ".lock"
    os.makedirs(os.path.dirname(path), exist_ok=True)
    while True:
        try:
            os.mkdir(lock)
            break
        except FileExistsError:
            try:
                stale = time.time() - os.stat(lock).st_mtime > 10
            except OSError:
                stale = False
            if stale:
                try:
                    os.rmdir(lock)
                except OSError:
                    pass
            else:
                time.sleep(0.02)
    try:
        try:
            document = json.load(open(path))
        except (OSError, ValueError):
            document = None
        document = update(document)
        temp = path + ".tmp" + str(os.getpid())
        handle = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(handle, "w") as file:
            json.dump(document, file)
        os.replace(temp, path)
    finally:
        try:
            os.rmdir(lock)
        except OSError:
            pass


def settings_update(settings):
    if not isinstance(settings, dict):
        settings = {}
    bots = settings.get("bots")
    if not isinstance(bots, dict):
        bots = {}
        settings["bots"] = bots
    bots["enabled"] = True
    return settings


def auth_update(auth):
    if not isinstance(auth, dict):
        auth = {}
    auth["prime-inference"] = json.loads(os.environ["BOT_PRIME_RECORD"])
    return auth


home = os.environ["HOME"]
locked_update(os.path.join(home, ".prime/agent/settings.json"), settings_update)
locked_update(os.path.join(home, ".prime/agent/auth.json"), auth_update)
# The nested context lands next to the guest registry, where the daemon
# reads it fresh at every spawn. A temp file plus an atomic replace keeps
# a crash from leaving a torn context behind.
nested = os.path.join(home, ".prime/agent/bots/nested.json")
os.makedirs(os.path.dirname(nested), exist_ok=True)
temp = nested + ".tmp" + str(os.getpid())
with open(temp, "w") as file:
    file.write(os.environ["BOT_NESTED_JSON"])
os.replace(temp, nested)
if os.environ.get("BOT_PRIME_CONFIG"):
    # The prime CLI's config: the placeholder key only, which the sandbox
    # API header rule swaps for the real key outside the VM.
    config = os.path.join(home, ".prime", "config.json")
    os.makedirs(os.path.dirname(config), exist_ok=True)
    temp = config + ".tmp" + str(os.getpid())
    handle = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(handle, "w") as file:
        file.write(os.environ["BOT_PRIME_CONFIG"])
    os.replace(temp, config)
PY
"#;

/// Writes a running plain bot's prime CLI config: the placeholder key
/// the sandbox API header rule swaps for the real key outside the VM.
/// The same write the bootstrap and the spawns grant perform, for a bot
/// whose rules a `/secrets` refresh just updated.
pub(super) const PRIME_CONFIG_SCRIPT: &str = r#"set -euo pipefail
export HOME="${HOME:-/root}"
python3 - <<'PY'
import os
path = os.path.join(os.environ["HOME"], ".prime", "config.json")
os.makedirs(os.path.dirname(path), exist_ok=True)
temp = path + ".tmp" + str(os.getpid())
handle = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
with os.fdopen(handle, "w") as file:
    file.write(os.environ["BOT_PRIME_CONFIG"])
os.replace(temp, path)
PY
"#;

/// Holds one attach open; dropping it detaches.
#[derive(Debug)]
pub struct AttachGuard {
    attached: Arc<Mutex<HashMap<String, usize>>>,
    bot_id: String,
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        let mut attached = lock(&self.attached);
        if let Some(count) = attached.get_mut(&self.bot_id) {
            *count -= 1;
            if *count == 0 {
                attached.remove(&self.bot_id);
            }
        }
    }
}

/// The outcome of one bot's in-place refresh
/// ([`BotManager::refresh_running`]).
#[derive(Debug)]
pub enum BotRefresh {
    /// The bot runs this binary's version now; the upgraded record.
    Refreshed(BotRecord),
    /// The bot was left exactly as it was: a guest that no longer ran
    /// (or that paused while this refresh waited for its lock), or one
    /// that runs a turn or background work. The record is its state, and
    /// `report` is what the pass says in its row: the live status the
    /// probe observed, `busy` for a guest mid-work, or `unknown` when
    /// the probe could not resolve the bot's sandbox. A skipped bot
    /// installs the version on its next wake.
    Skipped(BotRecord, &'static str),
}

/// The install's own busy re-check refused the daemon stop: the guest
/// started work while the install ran, so it was left exactly as it
/// was. The bot keeps its turn — the send or attach that woke it
/// fails, its follower still delivers the turn's answer and pauses the
/// bot after it settles — and the next wake upgrades it.
#[derive(Debug, thiserror::Error)]
#[error(
    "the bot guest was mid-turn while the install ran: it keeps its turn, pauses after it      settles, and upgrades on the next wake"
)]
struct InstallBusy;

/// The bot lifecycle for one Prime account. Lives in the supervisor process.
pub struct BotManager {
    pub(super) platform: Arc<dyn BotPlatform>,
    registry: Arc<Mutex<BotRegistry>>,
    /// The owner's subscription logins in the bots, and their refresher.
    pub(super) logins: Arc<Logins>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    attached: Arc<Mutex<HashMap<String, usize>>>,
    image: String,
    /// The owner's agent dir: its `factory.enabled` carries into the bot.
    pub(super) agent_dir: PathBuf,
    /// One client for the relay's registration and delete endpoints,
    /// built once (a per-call client buys nothing).
    relay_client: Option<reqwest::Client>,
    /// One checkpoint restore's poll cap ([`CHECKPOINT_RESTORE_TIMEOUT`]);
    /// tests shrink it so the timeout path runs in milliseconds.
    checkpoint_restore_timeout: Duration,
    /// A stuck resume's poll cap ([`RESUME_STUCK_TIMEOUT`]); tests shrink
    /// it likewise.
    resume_stuck_timeout: Duration,
    /// The wake's whole-operation budget ([`OPERATION_BUDGET`]); tests
    /// shrink it so a wake that outlives a restore's own cap runs in
    /// milliseconds.
    operation_budget: Duration,
}

impl BotManager {
    /// A manager over `platform` with the registry cached under `agent_dir`.
    ///
    /// # Errors
    /// Returns an error when the registry file exists but cannot be read.
    pub fn new(agent_dir: &Path, platform: Arc<dyn BotPlatform>) -> Result<Self> {
        let logins = Logins::new(Arc::clone(&platform), agent_dir);
        Self::with_logins(agent_dir, platform, logins)
    }

    /// A manager whose logins come from `logins`.
    ///
    /// # Errors
    /// Returns an error when the registry file exists but cannot be read.
    pub fn with_logins(
        agent_dir: &Path,
        platform: Arc<dyn BotPlatform>,
        logins: Logins,
    ) -> Result<Self> {
        Ok(Self {
            platform,
            registry: Arc::new(Mutex::new(BotRegistry::load(agent_dir)?)),
            logins: Arc::new(logins),
            locks: Mutex::new(HashMap::new()),
            attached: Arc::new(Mutex::new(HashMap::new())),
            image: resolve_bot_image(std::env::var(BOT_IMAGE_ENV).ok().as_deref()),
            agent_dir: agent_dir.to_path_buf(),
            // The relay calls are best effort, so a client that cannot be
            // built only skips them (as a per-call build failure did).
            relay_client: pa_ai::utils::tls::http_client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(REGISTRATION_TIMEOUT)
                .build()
                .map_err(|error| {
                    eprintln!("pa-daemon: bots: the relay client could not be built: {error}");
                    error
                })
                .ok(),
            checkpoint_restore_timeout: CHECKPOINT_RESTORE_TIMEOUT,
            resume_stuck_timeout: RESUME_STUCK_TIMEOUT,
            operation_budget: OPERATION_BUDGET,
        })
    }

    /// Shrink the restore and stuck-resume timeouts so tests exercise the
    /// timeout paths in milliseconds instead of minutes.
    #[cfg(test)]
    pub(crate) fn set_restore_timeouts(
        &mut self,
        checkpoint_restore: Duration,
        resume_stuck: Duration,
    ) {
        self.checkpoint_restore_timeout = checkpoint_restore;
        self.resume_stuck_timeout = resume_stuck;
    }

    /// Shrink the wake's operation budget so tests exercise the
    /// budget-expiry paths in milliseconds instead of minutes.
    #[cfg(test)]
    pub(crate) fn set_operation_budget(&mut self, budget: Duration) {
        self.operation_budget = budget;
    }

    /// Every known bot.
    #[must_use]
    pub fn list(&self) -> Vec<BotRecord> {
        lock(&self.registry).all()
    }

    /// One known bot.
    #[must_use]
    pub fn get(&self, bot_id: &str) -> Option<BotRecord> {
        lock(&self.registry).get(bot_id).cloned()
    }

    /// Mark an attach of `bot_id` until the guard drops.
    #[must_use]
    pub fn attach_guard(&self, bot_id: &str) -> AttachGuard {
        *lock(&self.attached).entry(bot_id.to_string()).or_default() += 1;
        AttachGuard {
            attached: Arc::clone(&self.attached),
            bot_id: bot_id.to_string(),
        }
    }

    /// Whether this daemon owns `record`'s lifecycle: its own bot, or, in a
    /// bot's daemon, a bot this bot spawned. Other rows are mirrors.
    #[must_use]
    pub fn manages(&self, record: &BotRecord) -> bool {
        record.parent_bot_id.is_none()
            || record.parent_bot_id
                == super::nested::NestedContext::read(&self.agent_dir).map(|context| context.bot_id)
    }

    /// Whether a bot `bot_id` spawned runs: a merged child row or a child
    /// this daemon spawned for it.
    #[must_use]
    pub fn runs_child(&self, bot_id: &str) -> bool {
        lock(&self.registry).all().iter().any(|child| {
            child.parent_bot_id.as_deref() == Some(bot_id)
                && matches!(child.status, BotStatus::Creating | BotStatus::Running)
        })
    }

    /// Whether this daemon may rewrite the record's credentials and
    /// network rules: a record it manages, plus the host-brokered
    /// children whose rules it planned and only it can rewrite. A guest
    /// daemon never qualifies: its nested context returns it early.
    #[must_use]
    pub fn manages_credentials(&self, record: &BotRecord) -> bool {
        self.manages(record)
            || (record.brokered && super::nested::NestedContext::read(&self.agent_dir).is_none())
    }

    /// True while an [`AttachGuard`] for `bot_id` is alive.
    #[must_use]
    pub fn attached(&self, bot_id: &str) -> bool {
        lock(&self.attached).contains_key(bot_id)
    }

    /// The bot's logins whose refresh failed or that expired.
    #[must_use]
    pub fn login_stale(&self, record: &BotRecord) -> Vec<String> {
        self.logins.stale(&record.logins)
    }

    #[cfg(test)]
    pub(super) fn login_refresher_running(&self) -> bool {
        *lock(&self.logins.refresher)
    }

    /// The error for a bot whose model runs on an expired owner login.
    #[must_use]
    pub fn login_expired(&self, record: &BotRecord) -> Option<String> {
        let provider = guest_provider(record);
        record
            .logins
            .iter()
            .any(|login| login == provider)
            .then(|| self.logins.expired(provider))
            .flatten()
    }

    /// Refresh the bot's logins that are due, update their secrets, and
    /// start the refresher for a running bot (also after a daemon restart,
    /// when the follow of a running bot comes here first).
    pub async fn refresh_logins(&self, record: &BotRecord) {
        if record.logins.is_empty() {
            return;
        }
        // Inside a bot the guest's auth holds placeholders, never
        // refreshable tokens: the owner's Mac refreshes the login secrets
        // the child's rules reference.
        if super::nested::NestedContext::read(&self.agent_dir).is_some() {
            return;
        }
        self.logins
            .tick(&record.logins.iter().cloned().collect())
            .await;
        if record.status == BotStatus::Running {
            self.watch_logins();
        }
    }

    /// Start the login refresher unless it runs. It refreshes the logins
    /// of running bots and stops once no running bot uses a login.
    fn watch_logins(&self) {
        // Inside a bot the guest's auth holds placeholders, never refreshable
        // tokens: the owner's Mac refreshes the login secrets children use.
        if super::nested::NestedContext::read(&self.agent_dir).is_some() {
            return;
        }
        let mut running = lock(&self.logins.refresher);
        if *running {
            return;
        }
        *running = true;
        let (logins, registry) = (Arc::clone(&self.logins), Arc::clone(&self.registry));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REFRESH_TICK).await;
                let in_use = {
                    let mut running = lock(&logins.refresher);
                    let in_use: BTreeSet<String> = lock(&registry)
                        .all()
                        .into_iter()
                        .filter(|record| record.status == BotStatus::Running)
                        .flat_map(|record| record.logins)
                        .collect();
                    if in_use.is_empty() {
                        *running = false;
                        return;
                    }
                    in_use
                };
                logins.tick(&in_use).await;
            }
        });
    }

    /// The credentials a `/secrets` refresh applies to `record`'s
    /// sandbox: the inherited nested set inside a bot (a guest holds no
    /// real key — its Prime record is the placeholder — so provisioning
    /// from its auth storage would replace a child's inherited sandbox
    /// API rule with one that injects the placeholder itself), else the
    /// current plan with `record`'s provider as the required one (the
    /// bot's own key or login stays required unless the user turned it
    /// off; then the new rules leave it out). The nested set is applied
    /// without the spawn gate, so a provider the owner revoked is
    /// stripped from the child's rules, not kept in place.
    async fn refresh_credentials(
        &self,
        record: &BotRecord,
    ) -> Result<(GuestCredentials, Vec<String>, Option<String>)> {
        let provider = guest_provider(record).to_string();
        let required = self.injects(&provider).await.then_some(provider.as_str());
        self.credentials_for(record, required, record.github).await
    }

    /// Send every running or paused bot its header rules again, from the
    /// current secrets plan. The platform replaces each sandbox's whole
    /// policy; a paused sandbox gets it on resume. A secret that the plan
    /// leaves out is gone from the new rules, the bot's own model key
    /// included. Returns one message per bot that kept its old rules.
    pub async fn refresh_network_rules(&self) -> Vec<String> {
        if super::nested::NestedContext::read(&self.agent_dir).is_some() {
            // A nested bot's children are host-owned: their rules were
            // planned by the owner daemon and only it can rewrite them.
            return Vec::new();
        }
        let mut failures = Vec::new();
        for bot in self.list() {
            let bot_lock = self.lock_for(&bot.bot_id);
            let _held = bot_lock.lock().await;
            let Ok(mut record) = self.record(&bot.bot_id) else {
                continue;
            };
            if !self.manages_credentials(&record) {
                continue;
            }
            let Some(sandbox_id) = record
                .sandbox_id
                .clone()
                .filter(|_| matches!(record.status, BotStatus::Running | BotStatus::Paused))
            else {
                continue;
            };
            if record.brokered {
                let expected_bot = bot_label(&record.bot_id);
                let expected_owner = owner_label(&record.owner_session_id);
                let expected_parent = record.parent_bot_id.as_deref().map(super::parent_label);
                let verified = match self.platform.get(&sandbox_id).await {
                    Ok(sandbox) => {
                        sandbox.labels.iter().any(|l| l == &expected_bot)
                            && sandbox.labels.iter().any(|l| l == &expected_owner)
                            && expected_parent
                                .as_deref()
                                .is_some_and(|p| sandbox.labels.iter().any(|l| l == p))
                    }
                    _ => false,
                };
                if !verified {
                    failures.push(format!(
                        "{}: skipped credential refresh for unverified brokered sandbox {sandbox_id}",
                        super::scrub_controls(&record.name)
                    ));
                    continue;
                }
            }
            let outcome = match self.refresh_credentials(&record).await {
                Ok((credentials, logins, relay_host)) => {
                    let prime_config = credentials.prime_config_json.clone();
                    let prime_rule = credentials
                        .network_rules
                        .contains_key(&super::credentials::sandbox_api_host());
                    match self
                        .platform
                        .set_network_rules(&sandbox_id, &credentials.network_rules)
                        .await
                    {
                        Ok(()) => Ok((
                            credentials.network_rules,
                            logins,
                            relay_host,
                            prime_config,
                            prime_rule,
                        )),
                        Err(error) => Err(anyhow::Error::from(error)),
                    }
                }
                Err(error) => Err(error),
            };
            match outcome {
                Ok((_rules, logins, relay_host, prime_config, prime_rule)) => {
                    record.logins = logins;
                    record.pause_rule_host = relay_host;
                    record.prime_rule = prime_rule;
                    let running = record.status == BotStatus::Running;
                    let watch = running && !record.logins.is_empty();
                    if !record.bots && running {
                        if let Some(config) = prime_config {
                            if let Err(error) =
                                self.write_guest_prime_config(&sandbox_id, &config).await
                            {
                                failures.push(format!(
                                    "{}: {error:#}",
                                    super::scrub_controls(&record.name)
                                ));
                            }
                        }
                    }
                    if let Err(error) = self.commit(&record) {
                        failures.push(format!(
                            "{}: {error:#}",
                            super::scrub_controls(&record.name)
                        ));
                    } else if watch {
                        self.watch_logins();
                    }
                }
                Err(error) => failures.push(format!(
                    "{}: {error:#}",
                    super::scrub_controls(&record.name)
                )),
            }
            if record.bots && record.status == BotStatus::Running {
                if let Err(error) = self.rewrite_nested_context(&record, &sandbox_id).await {
                    failures.push(format!(
                        "{}: {error:#}",
                        super::scrub_controls(&record.name)
                    ));
                }
            }
        }
        failures
    }

    /// The owner's nested-spawn limits from this daemon's settings:
    /// `bots.maxBots`, `bots.maxCpu`, and `bots.maxMemoryGb`, the values
    /// a bots-capable bot's context carries into its guest.
    async fn nested_limits(&self) -> Result<(usize, u32, u32)> {
        let agent_dir = self.agent_dir.clone();
        tokio::task::spawn_blocking(move || {
            let settings = pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir);
            (
                settings.get_bots_max_bots() as usize,
                settings.get_bots_max_cpu(),
                settings.get_bots_max_memory_gb(),
            )
        })
        .await
        .context("the bots limits read failed")
    }

    /// Rewrite a running bot's guest nested context: the same write
    /// `allow_spawns` performs, so the children see the current
    /// credentials, not the bootstrap-time snapshot.
    async fn rewrite_nested_context(&self, record: &BotRecord, sandbox_id: &str) -> Result<()> {
        let context = super::nested::NestedContext {
            bot_id: record.bot_id.clone(),
            brokered: true,
        };
        let owner_prime = self.bots_prime().await?;
        let prime = serde_json::to_value(pa_core::auth::AuthCredential::ApiKey {
            key: super::credentials::GUEST_API_KEY_PLACEHOLDER.to_string(),
            prime_team: owner_prime.team.clone(),
        })?;
        let mut env = BTreeMap::from([
            (
                "BOT_NESTED_JSON".to_string(),
                serde_json::to_string(&context)?,
            ),
            ("BOT_PRIME_RECORD".to_string(), prime.to_string()),
        ]);
        if owner_prime.bots_key.is_some() {
            let prime_config = super::credentials::guest_prime_config(
                owner_prime.cli_config.as_ref(),
                owner_prime.team.as_ref(),
            );
            env.insert("BOT_PRIME_CONFIG".to_string(), prime_config.to_string());
        }
        let output = self
            .exec_ready(
                sandbox_id,
                ALLOW_SPAWNS_SCRIPT,
                &env,
                None,
                Instant::now() + OPERATION_BUDGET,
            )
            .await?;
        check_exit("refresh the bot's nested context", &output)?;
        Ok(())
    }

    /// Write a running bot's guest prime CLI config (`config`): the
    /// placeholder-key document the bootstrap writes at spawn, for a bot
    /// whose rules a `/secrets` refresh just updated.
    async fn write_guest_prime_config(&self, sandbox_id: &str, config: &Value) -> Result<()> {
        let env = BTreeMap::from([("BOT_PRIME_CONFIG".to_string(), config.to_string())]);
        let output = self
            .exec_ready(
                sandbox_id,
                PRIME_CONFIG_SCRIPT,
                &env,
                None,
                Instant::now() + OPERATION_BUDGET,
            )
            .await?;
        check_exit("write the bot's prime CLI config", &output)?;
        Ok(())
    }

    /// Whether `bots.inject.<name>` gives bots the secret `name`.
    async fn injects(&self, name: &str) -> bool {
        let (agent_dir, name) = (self.agent_dir.clone(), name.to_string());
        tokio::task::spawn_blocking(move || {
            pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir)
                .get_bots_inject(&name)
        })
        .await
        .unwrap_or(true)
    }

    /// Record a settled guest turn.
    ///
    /// # Errors
    /// Returns an error for an unknown bot or a registry write failure.
    pub fn record_turn(&self, bot_id: &str) -> Result<()> {
        self.update(bot_id, |record| record.last_turn_at = Some(now_ms()))?;
        Ok(())
    }

    /// Adopt the guest session's live model and thinking into the record
    /// (from its `get_state` summary): the /bots row shows them, and the
    /// next create provisions the model's provider key. A summary without
    /// a model leaves the record alone. Lifecycle steps never write the
    /// model, so a concurrent lifecycle step keeps the adopted one.
    ///
    /// # Errors
    /// Returns an error when the registry cannot be written.
    pub fn adopt_guest_model(&self, bot_id: &str, state: &Value) -> Result<()> {
        let Some((model, thinking)) = guest_model_choice(state) else {
            return Ok(());
        };
        let mut registry = lock(&self.registry);
        let Some(record) = registry.get(bot_id) else {
            return Ok(());
        };
        // A `"default"` (unset) level keeps the record's thinking: the
        // summary cannot tell a deliberate clear from never-set, and the
        // record's seeds a new session.
        let thinking = thinking.or_else(|| record.thinking.clone());
        if record.model == model && record.thinking == thinking {
            return Ok(());
        }
        registry.update(bot_id, None, |record| {
            record.model = model;
            record.thinking = thinking;
        })?;
        Ok(())
    }

    /// Refuse a sandbox size above the owner's caps (`bots.maxCpu`,
    /// `bots.maxMemoryGb`), naming the cap, before any create runs. An
    /// omitted size reads as the small platform default, so a cap below
    /// the default refuses the default too. Inside a bot, the owner's
    /// caps ride the nested context: the guest's own settings never
    /// widen them.
    ///
    /// # Errors
    /// Returns an error when the effective size is above its cap, or the
    /// caps cannot be read.
    pub(super) async fn assert_within_size_caps(
        &self,
        cpu: Option<u32>,
        memory_gb: Option<u32>,
    ) -> Result<()> {
        let cpu = cpu.unwrap_or_else(super::platform::default_cpu_cores);
        let memory_gb = memory_gb.unwrap_or_else(super::platform::default_memory_gb);
        let agent_dir = self.agent_dir.clone();
        let (max_cpu, max_memory_gb) = tokio::task::spawn_blocking(move || {
            let settings = pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir);
            (
                settings.get_bots_max_cpu(),
                settings.get_bots_max_memory_gb(),
            )
        })
        .await
        .context("the bots size-cap settings read failed")?;
        if cpu > max_cpu {
            bail!(
                "the bot's cpu={cpu} exceeds bots.maxCpu {max_cpu}: pass a smaller cpu or raise \
                 bots.maxCpu in the daemon settings.json"
            );
        }
        if memory_gb > max_memory_gb {
            bail!(
                "the bot's memory_gb={memory_gb} exceeds bots.maxMemoryGb {max_memory_gb}: \
                 pass a smaller memory_gb or raise bots.maxMemoryGb in the daemon settings.json"
            );
        }
        Ok(())
    }

    /// Provision a new bot: a running sandbox with this binary's exact
    /// version installed and the bot session open in the guest daemon. A
    /// failed spawn deletes what it created.
    ///
    /// # Errors
    /// Returns an error when provisioning, the install, or the bootstrap fails.
    pub async fn spawn(&self, spec: &BotSpec) -> Result<BotRecord> {
        self.spawn_with_parent(spec, None, false).await
    }

    /// Spawns a child the host's nested broker owns: the record carries the
    /// parent link and the brokered mark, and the sandbox labels name the
    /// top owner so the child counts toward that owner's bot list.
    ///
    /// # Errors
    pub async fn spawn_brokered_child(
        &self,
        spec: &BotSpec,
        parent: &BotRecord,
    ) -> Result<BotRecord> {
        self.spawn_with_parent(spec, Some(&parent.bot_id), true)
            .await
    }

    async fn spawn_with_parent(
        &self,
        spec: &BotSpec,
        parent_bot_id: Option<&str>,
        brokered: bool,
    ) -> Result<BotRecord> {
        if super::has_control_chars(&spec.name) {
            bail!("bot name may not contain control characters");
        }
        let bot_lock = self.lock_for(&spec.bot_id);
        let _held = bot_lock.lock().await;
        if self.get(&spec.bot_id).is_some() {
            return self.ensure_running_locked(&spec.bot_id).await;
        }
        self.assert_within_size_caps(spec.cpu, spec.memory_gb)
            .await?;
        let label = bot_label(&spec.bot_id);
        let existing = retry(|| self.platform.list(&label)).await?;
        if existing.iter().any(|sandbox| !sandbox.status.is_terminal()) {
            bail!(
                "bot {} already has a sandbox but no record; restart the daemon to reconcile it",
                spec.bot_id
            );
        }
        let now = now_ms();
        lock(&self.registry).put(BotRecord {
            bot_id: spec.bot_id.clone(),
            name: spec.name.clone(),
            owner_session_id: spec.owner_session_id.clone(),
            owner_active_session_id: None,
            sandbox_id: None,
            status: BotStatus::Creating,
            checkpoint_id: None,
            older_checkpoint_ids: Vec::new(),
            // Set once a sandbox's install or version probe completes.
            version: String::new(),
            model: spec.model.clone(),
            thinking: spec.thinking.clone(),
            created_at: now,
            last_turn_at: None,
            guest_session_id: String::new(),
            guest_session_file: None,
            generation: 0,
            github: spec.github,
            git_identity: spec.git_identity.clone(),
            logins: Vec::new(),
            status_since: Some(now),
            running_ms: 0,
            // The pause token is minted (and its secret written) in
            // `ensure_running_locked`, once, only when a relay is set.
            pause_token: None,
            pause_rule_host: None,
            // The create sets it from the credentials it applies.
            prime_rule: false,
            bots: spec.bots,
            parent_bot_id: parent_bot_id.map(str::to_string),
            brokered,
            pause_at: None,
            pause_held: false,
            cpu: spec.cpu,
            memory_gb: spec.memory_gb,
            pending_guest: None,
        })?;
        if spec.bots {
            let mut spawns = read_spawns_marker(&self.agent_dir);
            spawns.insert(spec.bot_id.clone());
            write_spawns_marker(&self.agent_dir, &spawns)?;
        }
        match self.ensure_running_locked(&spec.bot_id).await {
            Ok(record) => Ok(record),
            Err(error) => {
                if let Err(cleanup) = self.delete_locked(&spec.bot_id).await {
                    return Err(error.context(format!("cleanup also failed: {cleanup:#}")));
                }
                Err(error)
            }
        }
    }

    /// Make a bot run: resume it when paused, keep it when running, restore
    /// it from its newest durable checkpoint, or boot it fresh. Installs this
    /// binary's version when the guest runs another one.
    ///
    /// # Errors
    /// Returns an error for an unknown bot or when every path fails.
    pub async fn ensure_running(&self, bot_id: &str) -> Result<BotRecord> {
        let bot_lock = self.lock_for(bot_id);
        let _held = bot_lock.lock().await;
        self.ensure_running_locked(bot_id).await
    }

    /// Bring one bot the registry says runs to this binary's version, in
    /// place: [`BotRefresh::Refreshed`] holds the upgraded record. A bot
    /// whose record no longer says Running — it paused while this refresh
    /// waited for its lock — is [`BotRefresh::Skipped`]: it stays as it is
    /// and installs the version on its next wake. The platform is the
    /// source of truth for what runs now: a guest that self-paused or a
    /// sandbox that ended leaves a stale Running row, and refreshing only
    /// what runs means never waking or recreating it. The record is read
    /// under the bot's lock, so a pause that completes first is never
    /// undone.
    ///
    /// The refresh never wakes or recreates: the install runs against the
    /// sandbox the probe found running, and a bot that stopped being the
    /// platform's `Running` between the probe and the install is skipped,
    /// not resumed. A guest that runs a turn or background work is
    /// skipped as busy for the same reason — the install stops its
    /// daemon — and installs the version on its next wake.
    ///
    /// # Errors
    /// Returns an error for an unknown bot, a bot another bot's daemon
    /// owns, or a failed upgrade.
    pub async fn refresh_running(&self, bot_id: &str) -> Result<BotRefresh> {
        let bot_lock = self.lock_for(bot_id);
        let _held = bot_lock.lock().await;
        let record = self.record(bot_id)?;
        if !self.manages(&record) {
            bail!(
                "the bot {} belongs to another bot; it upgrades on its next wake",
                record.name
            );
        }
        if record.status != BotStatus::Running {
            let status = record.status.as_str();
            return Ok(BotRefresh::Skipped(record, status));
        }
        // The probe resolves like every other path: it can delete an
        // Error sandbox, drop duplicates, and record what it observed
        // about a stale Running row, so the skip row is re-read after it.
        let mut probe = record.clone();
        let live = self.resolve_existing(&mut probe).await?;
        let Some(sandbox) = live.filter(|sandbox| sandbox.status == BotStatus::Running) else {
            let (skipped, report) = self.skipped_after_probe(bot_id, &probe);
            return Ok(BotRefresh::Skipped(skipped, report));
        };
        let mut record = self.record(bot_id)?;
        record.sandbox_id = Some(sandbox.id.clone());
        // A guest mid-turn loses its answer to the install's daemon stop,
        // so a busy guest is skipped, not upgraded.
        if self.guest_busy(&record).await {
            return Ok(BotRefresh::Skipped(record, "busy"));
        }
        // The pause the probe could still have missed: re-check what the
        // platform says before the install runs against the sandbox.
        let rechecked = retry(|| self.platform.get(&sandbox.id)).await?;
        if rechecked.status != BotStatus::Running {
            record.status = rechecked.status;
            // The observed status lands in the registry, so the /bots
            // listing and the running-time accounting do not keep a
            // stale Running row.
            self.commit_observed(&record).await?;
            return Ok(BotRefresh::Skipped(record, rechecked.status.as_str()));
        }
        let deadline = Instant::now() + OPERATION_BUDGET;
        // Refresh expiring/expired owner logins (including MCP OAuth access
        // tokens) and ensure the periodic refresher runs before bootstrapping.
        self.refresh_logins(&record).await;
        if let Err(error) = self
            .install_and_bootstrap(&mut record, false, deadline)
            .await
        {
            // The install's busy refusal leaves the guest running: the
            // pass reports it skipped, not failed.
            if error.downcast_ref::<InstallBusy>().is_some() {
                return Ok(BotRefresh::Skipped(record, "busy"));
            }
            return Err(error);
        }
        // The in-place upgrade skipped the wake path's relay
        // preparation: the token must exist and the sandbox's rules must
        // carry the pause rule, or the guest's idle self-pause would
        // authenticate with the placeholder and fail. It skipped the
        // sandbox API rule reconciliation too: the bootstrap just wrote
        // the guest's prime CLI config, and a sandbox whose rules
        // predate the rule would send a placeholder nobody replaces.
        // Best effort, like the wake: a failed push leaves the stale
        // marker, so the next wake retries it.
        let relay_host = self.relay_settings().await.rule_host();
        self.ensure_pause_token(&mut record, relay_host.as_deref())
            .await?;
        let prime_rule_due = !record.prime_rule
            && self
                .bots_prime()
                .await
                .is_ok_and(|prime| prime.bots_key.is_some());
        if (relay_host.is_some() && record.pause_rule_host != relay_host) || prime_rule_due {
            if let Err(error) = self.push_relay_rules(&mut record, &sandbox).await {
                eprintln!(
                    "pa-daemon: bots: {}: the relay rules push failed: {error:#}",
                    record.name
                );
            }
        }
        let record = self.commit(&record)?;
        Ok(BotRefresh::Refreshed(record))
    }

    /// The skip row after a probe that found no live sandbox: the record
    /// the probe left (its observations are committed), and what the row
    /// reports. A probe that observed the sandbox paused or ended reports
    /// that state; one that only found nothing reports `unknown`, because
    /// a platform answer that showed no sandbox does not prove the bot
    /// stopped, and an operator must not read a live bot as down.
    fn skipped_after_probe(&self, bot_id: &str, probe: &BotRecord) -> (BotRecord, &'static str) {
        let record = self.record(bot_id).unwrap_or_else(|_| probe.clone());
        let report = if record.status == BotStatus::Running {
            "unknown"
        } else {
            record.status.as_str()
        };
        (record, report)
    }

    /// Whether the bot's guest runs work the refresh must not kill: the
    /// same predicate the idle pause reads, asked over the guest daemon's
    /// own socket. Only a valid idle report allows the install: a probe
    /// that times out, fails, or answers garbage reads as busy, so an
    /// unreadable guest is left to upgrade on its next wake instead of
    /// being killed mid-answer.
    async fn guest_busy(&self, record: &BotRecord) -> bool {
        let Some(sandbox_id) = record.sandbox_id.as_deref() else {
            return false;
        };
        let env = BTreeMap::from([
            (
                "BOT_DAEMON_SOCKET".to_string(),
                super::GUEST_DAEMON_SOCKET.to_string(),
            ),
            ("BOT_SESSION".to_string(), record.guest_session_id.clone()),
            // The command envelope's protocol is this build's own: the
            // guest runs the same version, so the probe speaks it.
            (
                "BOT_PROTOCOL_NAME".to_string(),
                pa_types::daemon::DAEMON_PROTOCOL_NAME.to_string(),
            ),
            (
                "BOT_PROTOCOL_VERSION".to_string(),
                pa_types::daemon::DAEMON_PROTOCOL_VERSION.to_string(),
            ),
        ]);
        // Short of the operation budget: a guest whose daemon hung must
        // not stretch the refresh. The script's own socket timeout bounds
        // it, and the whole await is wrapped: the platform exec's own
        // wait is minutes, and the probe must not hold the bot's lock
        // past its deadline waiting on a silent guest.
        let deadline = Instant::now() + Duration::from_secs(60);
        let probe = tokio::time::timeout(
            Duration::from_secs(60),
            self.exec_ready(
                sandbox_id,
                version::GUEST_STATE_SCRIPT,
                &env,
                None,
                deadline,
            ),
        )
        .await;
        // Every failure reads as busy: only a valid report that answers
        // idle lets the install run.
        let Ok(output) = probe else {
            return true;
        };
        let Ok(output) = output else {
            return true;
        };
        if output.exit_code != 0 {
            return true;
        }
        let Ok(state) = serde_json::from_str::<serde_json::Value>(output.stdout.trim()) else {
            return true;
        };
        super::replies::guest_pause_busy_flags(&state)
    }

    /// Pause a bot. Records the pause checkpoint. When the platform refuses
    /// the pause, takes a durable checkpoint and deletes the sandbox.
    ///
    /// # Errors
    /// Returns an error for an unknown bot or a failed pause.
    pub async fn pause(&self, bot_id: &str) -> Result<BotRecord> {
        let options = pa_sandbox::PauseOptions {
            wake_on_request: true,
            ..pa_sandbox::PauseOptions::default()
        };
        self.pause_with(bot_id, &options).await
    }

    /// # Errors
    pub async fn pause_with(
        &self,
        bot_id: &str,
        options: &pa_sandbox::PauseOptions,
    ) -> Result<BotRecord> {
        pa_sandbox::validate_pause_options(options)?;
        let bot_lock = self.lock_for(bot_id);
        let _held = bot_lock.lock().await;
        self.pause_locked(bot_id, options).await
    }

    async fn pause_locked(
        &self,
        bot_id: &str,
        options: &pa_sandbox::PauseOptions,
    ) -> Result<BotRecord> {
        let deadline = Instant::now() + OPERATION_BUDGET;
        let mut record = self.record(bot_id)?;
        let mut sandbox = self.resolve_existing(&mut record).await?;
        if let Some(found) = sandbox.take_if(|found| found.status == BotStatus::Creating) {
            match self.poll_until_running(&found.id, deadline).await? {
                PollOutcome::Running(running) => sandbox = Some(running),
                PollOutcome::Ended => lose_sandbox(&mut record),
                PollOutcome::TimedOut => {
                    return Err(anyhow!(
                        "bot sandbox {} did not run within the operation budget",
                        found.id
                    ))
                }
            }
        }
        let Some(sandbox) = sandbox else {
            record.sandbox_id = None;
            record.status = BotStatus::Stopped;
            return self.commit(&record);
        };
        if sandbox.status == BotStatus::Running {
            match retry(|| self.platform.pause_with(&sandbox.id, options)).await {
                Ok(checkpoint) => {
                    if let Some(checkpoint) = checkpoint {
                        self.replace_checkpoint(&mut record, checkpoint).await?;
                    }
                    self.poll_until_paused(&sandbox, deadline).await?;
                }
                Err(PlatformError::Other(reason)) => {
                    eprintln!("pa-daemon: bot {bot_id}: pause refused ({reason}); checkpointing and deleting");
                    let checkpoint = retry(|| self.platform.checkpoint(&sandbox.id)).await?;
                    self.replace_checkpoint(&mut record, checkpoint.clone())
                        .await?;
                    self.platform.wait_checkpoint(&checkpoint).await?;
                    self.prune_checkpoints(&mut record).await?;
                    retry(|| self.platform.delete(&sandbox.id)).await?;
                    lose_sandbox(&mut record);
                    return self.commit(&record);
                }
                Err(error) => return Err(error).context("pause bot sandbox"),
            }
        }
        let mut pruned = record.clone();
        if let Err(error) = self.prune_checkpoints(&mut pruned).await {
            eprintln!("pa-daemon: bot {bot_id}: post-pause checkpoint prune failed: {error:#}");
        }
        let mut record = self.record(bot_id).unwrap_or(record);
        record.status = BotStatus::Paused;
        self.commit(&record)
    }

    /// Delete every sandbox the bot's label names and its checkpoints, then
    /// forget the bot. A checkpoint that fails to delete is kept in the
    /// registry, and boot reconcile tries it again. Deleting an unknown bot succeeds.
    /// The bot's descendants go too.
    ///
    /// # Errors
    /// Returns an error when a sandbox delete fails.
    pub async fn delete(&self, bot_id: &str) -> Result<()> {
        let bot_lock = self.lock_for(bot_id);
        let _held = bot_lock.lock().await;
        let owner = self
            .get(bot_id)
            .map(|record| record.owner_session_id)
            .unwrap_or_default();
        let mut visited = std::collections::HashSet::from([bot_id.to_string()]);
        self.delete_tree_locked(bot_id, &owner, &mut visited).await
    }

    /// Delete `bot_id` and the bots it spawned. Its own sandboxes go first,
    /// so it cannot create a child after the sweep looked. Each child is
    /// settled under its own lock, with `owner` and `visited` guards so a
    /// forged label cycle or foreign owner sandbox is never touched.
    async fn delete_tree_locked(
        &self,
        bot_id: &str,
        owner: &str,
        visited: &mut std::collections::HashSet<String>,
    ) -> Result<()> {
        let record = self.get(bot_id);
        self.delete_sandboxes(bot_id, record.as_ref()).await?;
        let mut children: Vec<String> = lock(&self.registry)
            .all()
            .into_iter()
            .filter(|record| record.parent_bot_id.as_deref() == Some(bot_id))
            .map(|record| record.bot_id)
            .filter(|child| super::is_valid_bot_id(child))
            .collect();
        let parent = super::parent_label(bot_id);
        for sandbox in retry(|| self.platform.list(&parent)).await? {
            if sandbox.status == BotStatus::Stopped {
                continue;
            }
            let bot_labels = sandbox
                .labels
                .iter()
                .filter(|label| label.starts_with(&format!("{BOT_LABEL}:")))
                .count();
            if bot_labels != 1 {
                continue;
            }
            let Some(child) = label_value(&sandbox.labels, &format!("{BOT_LABEL}:")) else {
                continue;
            };
            if !super::is_valid_bot_id(&child) {
                continue;
            }
            if !owner.is_empty()
                && label_value(&sandbox.labels, &format!("{BOT_LABEL}-owner:"))
                    .is_none_or(|labelled| labelled != owner)
            {
                continue;
            }
            children.push(child);
        }
        children.sort();
        children.dedup();
        children.retain(|child| !visited.contains(child));
        for child in children {
            if !visited.insert(child.clone()) {
                continue;
            }
            let child_lock = self.lock_for(&child);
            let _held = child_lock.lock().await;
            Box::pin(self.delete_tree_locked(&child, owner, visited)).await?;
        }
        self.delete_locked(bot_id).await
    }

    /// The bots of `owner_session_id` this daemon can see: its registry's
    /// records plus every sandbox the owner label names (children another
    /// daemon spawned).
    ///
    /// # Errors
    /// Returns an error when the label listing fails.
    pub async fn owner_bot_ids(&self, owner_session_id: &str) -> Result<BTreeSet<String>> {
        // A merged child's record names its parent bot's guest session as
        // the owner; the parent's record names this owner. Both count, so
        // a stopped child with a checkpoint still holds a cap slot.
        let records = lock(&self.registry).all();
        let owners: BTreeMap<String, String> = records
            .iter()
            .map(|record| (record.bot_id.clone(), record.owner_session_id.clone()))
            .collect();
        let mut bot_ids: BTreeSet<String> = records
            .into_iter()
            .filter(|record| {
                record.owner_session_id == owner_session_id
                    || record
                        .parent_bot_id
                        .as_deref()
                        .and_then(|parent| owners.get(parent))
                        .is_some_and(|owner| *owner == owner_session_id)
            })
            .map(|record| record.bot_id)
            .collect();
        let label = owner_label(owner_session_id);
        for sandbox in retry(|| self.platform.list(&label)).await? {
            // A terminated sandbox is a deleted bot: it must not keep
            // counting against the owner's bots.maxBots cap.
            if sandbox.status.is_terminal() {
                continue;
            }
            if let Some(bot_id) = label_value(&sandbox.labels, &format!("{BOT_LABEL}:")) {
                bot_ids.insert(bot_id);
            }
        }
        Ok(bot_ids)
    }

    /// Merge a bot's children (its daemon's `list_bots` rows) into this
    /// registry: each row upserts, a child that vanished from the rows is
    /// deleted (the bot deleted it itself). A row without a sandbox or
    /// checkpoint never provisioned and is skipped. A parent without the
    /// spawns grant merges nothing: only a bot that may spawn bots has
    /// children, so a plain bot's guest cannot inject rows.
    ///
    /// # Errors
    /// Returns an error when a vanished child cannot be deleted or the
    /// registry cannot be written.
    pub async fn merge_children(&self, parent_bot_id: &str, rows: &[Value]) -> Result<()> {
        // Under the parent's lifecycle lock, in lock order with the delete
        // cascade, and never for a parent that is already gone: a stale
        // guest snapshot must not resurrect children the cascade removed.
        let parent_lock = self.lock_for(parent_bot_id);
        let _held = parent_lock.lock().await;
        let Some(parent) = self.get(parent_bot_id) else {
            return Ok(());
        };
        // Only a bot allowed to spawn bots has children. A guest without
        // that grant cannot make this daemon adopt rows at all, so its
        // answer is never trusted enough to merge or delete through.
        if !parent.bots {
            return Ok(());
        }
        // The owner's bot list cap bounds the accepted rows too: a guest
        // cannot mirror an unbounded child list into this registry. The
        // host's own settings carry the cap; the broker enforces the same
        // one when it spawns a child.
        let max_bots = self.nested_limits().await?.0;
        let existing_children: BTreeSet<String> = lock(&self.registry)
            .all()
            .into_iter()
            .filter(|record| record.parent_bot_id.as_deref() == Some(parent_bot_id))
            .map(|record| record.bot_id)
            .collect();
        // The owner's bots this registry already holds (the parent
        // included): the same count the spawn cap checks.
        let owned = lock(&self.registry)
            .all()
            .into_iter()
            .filter(|record| record.owner_session_id == parent.owner_session_id)
            .count();
        let mut seen = BTreeSet::new();
        let mut new_children = 0_usize;
        let mut accepted: Vec<BotRecord> = Vec::new();
        for row in rows {
            let existing = self.get_from_row(row);
            // Host-brokered children are authoritative on the host: never
            // let a guest child-list row overwrite their sandboxId, github
            // flag, or model.
            if existing.as_ref().is_some_and(|record| record.brokered) {
                continue;
            }
            let Some(record) =
                Self::merge_child_row(row, parent_bot_id, &parent.owner_session_id, existing)
            else {
                continue;
            };
            // A duplicate id in one answer is a torn or forged snapshot:
            // the first row wins and the rest are dropped.
            if !seen.insert(record.bot_id.clone()) {
                continue;
            }
            // A row for a child the registry never held takes a slot under
            // the owner's cap; rows past it are dropped before anything is
            // written.
            if !existing_children.contains(&record.bot_id) {
                new_children += 1;
                if owned + new_children > max_bots {
                    new_children -= 1;
                    seen.remove(&record.bot_id);
                    eprintln!(
                        "pa-daemon: bots: {parent_bot_id}: a mirrored child row was dropped: \
                         the owner's bot list is at bots.maxBots {max_bots}"
                    );
                    continue;
                }
            }
            accepted.push(record);
        }
        // One registry write carries every accepted row: a wide child list
        // is one bounded save, not one full-file rewrite per row.
        lock(&self.registry).put_all(accepted)?;
        let vanished: Vec<String> = lock(&self.registry)
            .all()
            .into_iter()
            .filter(|record| {
                // A brokered child is host-owned: its row lives until the
                // broker deletes it, not until the guest's list drops it.
                record.parent_bot_id.as_deref() == Some(parent_bot_id)
                    && !record.brokered
                    && !seen.contains(&record.bot_id)
            })
            .map(|record| record.bot_id)
            .collect();
        for bot_id in vanished {
            // An older guest snapshot omits a child that still runs; the
            // platform listing is the truth, so a live child is kept and
            // only its stale registry row waits for the next sync.
            let label = bot_label(&bot_id);
            let live = retry(|| self.platform.list(&label))
                .await?
                .into_iter()
                .any(|sandbox| !sandbox.status.is_terminal());
            if live {
                continue;
            }
            let bot_lock = self.lock_for(&bot_id);
            let _held = bot_lock.lock().await;
            self.delete_locked(&bot_id).await?;
        }
        Ok(())
    }

    /// Validates one guest-reported child row into a record. The owner is
    /// always the named registry's value, never the row's own claim.
    fn merge_child_row(
        row: &Value,
        parent_bot_id: &str,
        owner_session_id: &str,
        existing: Option<BotRecord>,
    ) -> Option<BotRecord> {
        let claims_parent = row
            .get("parentBotId")
            .and_then(Value::as_str)
            .is_none_or(|parent| parent == parent_bot_id);
        let foreign = existing
            .as_ref()
            .is_some_and(|record| record.parent_bot_id.as_deref() != Some(parent_bot_id));
        if !claims_parent || foreign {
            return None;
        }
        child_record(row, parent_bot_id, owner_session_id, existing)
    }

    /// Adopts a host-brokered child row into this (guest-side) registry so
    /// the bot's own daemon can list and message it. The row came from the
    /// owner daemon over the link; the platform objects stay host-owned,
    /// and the owner is this bot's session so its kernel's list and
    /// messaging filters match the child.
    ///
    /// # Errors
    pub fn adopt_child_row(
        &self,
        row: &Value,
        parent_bot_id: &str,
        owner_session_id: &str,
    ) -> Result<Option<BotRecord>> {
        let existing = self.get_from_row(row);
        let Some(record) = Self::merge_child_row(row, parent_bot_id, owner_session_id, existing)
        else {
            return Ok(None);
        };
        lock(&self.registry).put_all(vec![record.clone()])?;
        Ok(Some(record))
    }

    /// Drops the local row of a child the host's broker deleted. Only a row
    /// that names this bot as its parent is removed.
    ///
    /// # Errors
    pub fn forget_child(&self, bot_id: &str) -> Result<()> {
        let own = super::nested::NestedContext::read(&self.agent_dir).map(|context| context.bot_id);
        let Some(record) = self.get(bot_id) else {
            return Ok(());
        };
        if record.parent_bot_id.is_none() || record.parent_bot_id != own {
            return Ok(());
        }
        lock(&self.registry).remove(bot_id)?;
        super::harness_sync::remove_base(&self.agent_dir, bot_id);
        super::ledger::BotLedger::new(&self.agent_dir, bot_id).delete();
        Ok(())
    }

    /// The registry record a row's bot id already has, when it does.
    fn get_from_row(&self, row: &Value) -> Option<BotRecord> {
        lock(&self.registry)
            .get(row.get("botId")?.as_str()?)
            .cloned()
    }

    /// Give a running bot the ability to spawn bots without a respawn: the
    /// platform secret and header rule that inject the owner's sandbox API
    /// key, the guest settings and nested context, and the record flag.
    /// The whole network policy is replaced, so the current plan's rules
    /// are rebuilt and kept, with the sandbox API rule added.
    ///
    /// # Errors
    /// Returns an error for an unknown or not running bot, or when the
    /// rule, the guest write, or the registry write fails.
    pub async fn allow_spawns(&self, bot_id: &str) -> Result<BotRecord> {
        let bot_lock = self.lock_for(bot_id);
        let _held = bot_lock.lock().await;
        let mut record = self.record(bot_id)?;
        let sandbox_id = record
            .sandbox_id
            .clone()
            .context("the bot has no sandbox")?;
        if record.status != BotStatus::Running {
            bail!(
                "the bot {} is {}; only a running bot can be given bot spawns",
                record.name,
                record.status.as_str()
            );
        }
        if record.parent_bot_id.is_some() {
            bail!(
                "the bot {} is itself a bot's child; bots nest two levels deep \
                 (owner -> bot -> bot), so it cannot be given bot spawns",
                record.name
            );
        }
        record.bots = true;
        // The merged policy: the current plan's rules plus the sandbox API
        // rule (the plan is what every /secrets refresh would set).
        let (credentials, logins, _) = self.guest_credentials(&record, record.github).await?;
        retry(|| {
            self.platform
                .set_network_rules(&sandbox_id, &credentials.network_rules)
        })
        .await?;
        record.prime_rule = credentials
            .network_rules
            .contains_key(&super::credentials::sandbox_api_host());
        // The refresher follows the logins the new rules carry, so a newly
        // injected login keeps refreshing (as `refresh_network_rules` does).
        record.logins = logins;
        if !record.logins.is_empty() {
            self.refresh_logins(&record).await;
            self.watch_logins();
        }
        // A bot granted spawns installs its children from the guest's
        // local-tarball copy, and children can spawn as soon as the
        // nested context lands. A plain bot's wakes never checked the
        // copy, so ensure it first: a checkpoint restore may have lost
        // it, and a failed restore refuses the grant before the guest
        // gains the spawn gate.
        let source = ReleaseSource::resolve();
        let local = version::local_version();
        self.ensure_guest_tarball(
            &sandbox_id,
            &source,
            local,
            Instant::now() + OPERATION_BUDGET,
        )
        .await?;
        self.rewrite_nested_context(&record, &sandbox_id).await?;
        let mut spawns = read_spawns_marker(&self.agent_dir);
        spawns.insert(bot_id.to_string());
        write_spawns_marker(&self.agent_dir, &spawns)?;
        self.commit(&record)
    }

    /// Rebuild the cache from labels: newest live sandbox per bot wins, the
    /// others are deleted; a lost registry record is rebuilt from the labels;
    /// a record whose sandbox is gone becomes `Stopped`. A bot this registry
    /// never held is rebuilt only when its owner label names a session of
    /// this agent dir: the team account carries every agent dir's bots, and a
    /// foreign bot is never adopted, paused, or deleted here.
    ///
    /// # Errors
    /// Returns an error when listing or a duplicate delete fails.
    pub async fn reconcile_on_boot(&self) -> Result<()> {
        let mut bot_ids = BTreeSet::new();
        // Inside a bot, the listing scope is this bot's children only: the
        // owner's own bots belong to another daemon's registry.
        let nested = super::nested::NestedContext::read(&self.agent_dir);
        let scope = nested.as_ref().map_or_else(
            || BOT_LABEL.to_string(),
            |context| super::parent_label(&context.bot_id),
        );
        // The owned-session proof is read once, and only when the listing
        // shows a bot this registry never had: the session walk and the
        // spawn ledger are wasted work when every listed bot is known.
        let mut owned_sessions: Option<BTreeSet<String>> = None;
        for sandbox in retry(|| self.platform.list(&scope)).await? {
            if sandbox.status.is_terminal() {
                continue;
            }
            let Some(bot_id) = label_value(&sandbox.labels, &format!("{BOT_LABEL}:")) else {
                continue;
            };
            if !super::is_valid_bot_id(&bot_id) {
                continue;
            }
            if self.get(&bot_id).is_none() {
                // The nested (guest) scope lists only sandboxes carrying
                // this bot's parent label, which proves them its children;
                // their owner label names the top owner, not a local
                // session, so the owner lookup never applies there.
                let proved = if nested.is_some() {
                    true
                } else {
                    match label_value(&sandbox.labels, &format!("{BOT_LABEL}-owner:")) {
                        Some(owner) => {
                            owned_session(&owner, &self.agent_dir, &mut owned_sessions).await?
                        }
                        None => false,
                    }
                };
                if !proved {
                    continue;
                }
            }
            bot_ids.insert(bot_id);
        }
        // Wakes and deletes may run meanwhile: each bot is settled under its
        // lock, against a fresh listing and a fresh read of its record. The
        // per-bot steps run with small bounded concurrency, so a wide
        // registry does not settle one platform call at a time.
        let outcomes = stream::iter(bot_ids)
            .map(|bot_id| async move {
                let bot_lock = self.lock_for(&bot_id);
                let _held = bot_lock.lock().await;
                let label = bot_label(&bot_id);
                let mut sandboxes: Vec<BotSandbox> = retry(|| self.platform.list(&label))
                    .await?
                    .into_iter()
                    .filter(|sandbox| {
                        !sandbox.status.is_terminal() && sandbox.labels.contains(&label)
                    })
                    .collect();
                sort_newest_first(&mut sandboxes);
                let Some(chosen) = sandboxes.first() else {
                    return Ok(None);
                };
                for extra in &sandboxes[1..] {
                    eprintln!(
                        "pa-daemon: bot {bot_id}: deleting duplicate sandbox {}",
                        extra.id
                    );
                    retry(|| self.platform.delete(&extra.id)).await?;
                }
                if let Some(mut record) = self.get(&bot_id) {
                    if record.parent_bot_id.is_none()
                        && read_spawns_marker(&self.agent_dir).contains(&bot_id)
                    {
                        record.bots = true;
                    }
                    record.sandbox_id = Some(chosen.id.clone());
                    record.status = chosen.status;
                    self.commit_observed(&record).await?;
                    if self.manages(&record) && chosen.status != BotStatus::Creating {
                        if let Err(error) = self.prune_checkpoints(&mut record).await {
                            eprintln!(
                                "pa-daemon: bot {bot_id}: boot checkpoint prune failed: {error:#}"
                            );
                        }
                    }
                } else {
                    // An id the labels forged into a path shape is never
                    // adopted: the sandbox stays alone until its owner
                    // claims it.
                    let Some(mut record) = rebuilt_record(&bot_id, chosen) else {
                        return Ok(None);
                    };
                    record.bots |= record.parent_bot_id.is_none()
                        && read_spawns_marker(&self.agent_dir).contains(&bot_id);
                    lock(&self.registry).put(record.clone())?;
                    if self.manages(&record) && chosen.status != BotStatus::Creating {
                        if let Err(error) = self.prune_checkpoints(&mut record).await {
                            eprintln!(
                                "pa-daemon: bot {bot_id}: boot checkpoint prune failed: {error:#}"
                            );
                        }
                    }
                }
                Ok(Some(bot_id))
            })
            .buffer_unordered(BOOT_RECONCILE_BOTS_AT_ONCE)
            .collect::<Vec<Result<Option<String>, anyhow::Error>>>()
            .await;
        let mut settled = BTreeSet::new();
        for outcome in outcomes {
            if let Some(bot_id) = outcome? {
                settled.insert(bot_id);
            }
        }
        let remaining: Vec<String> = self
            .list()
            .into_iter()
            .map(|listed| listed.bot_id)
            .filter(|bot_id| !settled.contains(bot_id))
            .collect();
        let outcomes = stream::iter(remaining)
            .map(|bot_id| async move {
                let bot_lock = self.lock_for(&bot_id);
                let _held = bot_lock.lock().await;
                let Some(mut record) = self.get(&bot_id) else {
                    return Ok(());
                };
                let Some(sandbox_id) = record.sandbox_id.clone() else {
                    return Ok(());
                };
                match retry(|| self.platform.get(&sandbox_id)).await {
                    Ok(sandbox) if !sandbox.status.is_terminal() => record.status = sandbox.status,
                    Ok(_) | Err(PlatformError::NotFound(_)) => lose_sandbox(&mut record),
                    Err(error) => return Err(error.into()),
                }
                self.commit_observed(&record).await?;
                Ok(())
            })
            .buffer_unordered(BOOT_RECONCILE_BOTS_AT_ONCE)
            .collect::<Vec<Result<(), anyhow::Error>>>()
            .await;
        for outcome in outcomes {
            outcome?;
        }
        let orphans = lock(&self.registry).orphans();
        self.delete_orphans(orphans).await?;
        // Refresh logins of bots already Running across a daemon restart and
        // restart the periodic refresher so standing bots keep fresh tokens
        // even before any Mac-side follow occurs.
        if nested.is_none() {
            let in_use: BTreeSet<String> = lock(&self.registry)
                .all()
                .into_iter()
                .filter(|record| record.status == BotStatus::Running)
                .flat_map(|record| record.logins)
                .collect();
            if !in_use.is_empty() {
                self.logins.tick(&in_use).await;
                self.watch_logins();
            }
        }
        Ok(())
    }

    fn lock_for(&self, bot_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.locks).entry(bot_id.to_string()).or_default())
    }

    fn record(&self, bot_id: &str) -> Result<BotRecord> {
        self.get(bot_id)
            .ok_or_else(|| anyhow!("unknown bot {bot_id}"))
    }

    /// Change one record under the registry lock and persist it; returns
    /// the stored record. A status change stamps `status_since` and closes
    /// a running interval ([`BotRegistry::update`]).
    pub(super) fn update(
        &self,
        bot_id: &str,
        change: impl FnOnce(&mut BotRecord),
    ) -> Result<BotRecord> {
        lock(&self.registry).update(bot_id, None, change)
    }

    /// Store the lifecycle fields a lifecycle step changed on its working
    /// copy, and return the stored record. Fields written outside the
    /// bot's lock (the settled-turn time, the adopted model) and the status
    /// accounting stay as stored.
    pub(super) fn commit(&self, record: &BotRecord) -> Result<BotRecord> {
        self.update(&record.bot_id, |stored| copy_lifecycle(record, stored))
    }

    /// Like [`Self::commit`], for a status this daemon observed on the
    /// platform, not one it set: a running interval that ended off-process
    /// (a self-pause while this daemon was down, a lost sandbox) ends at
    /// the platform's newest checkpoint time after it started, which a
    /// pause takes, else now.
    ///
    /// # Errors
    /// Returns an error for an unknown bot or a registry write failure.
    async fn commit_observed(&self, record: &BotRecord) -> Result<BotRecord> {
        let since = self
            .get(&record.bot_id)
            .filter(|stored| {
                stored.status == BotStatus::Running && record.status != BotStatus::Running
            })
            .and_then(|stored| stored.status_since);
        let label = bot_label(&record.bot_id);
        let ended = match since {
            // A failed listing ends the interval now: the estimate stays an upper bound.
            Some(since) => retry(|| self.platform.list_checkpoints(&label))
                .await
                .ok()
                .and_then(|checkpoints| {
                    checkpoints
                        .iter()
                        .filter(|checkpoint| !checkpoint.failed)
                        .filter_map(|checkpoint| {
                            crate::util::iso_to_unix_ms(&checkpoint.created_at)
                        })
                        .filter_map(|at| i64::try_from(at).ok())
                        .filter(|at| *at > since)
                        .max()
                }),
            None => None,
        };
        lock(&self.registry).update(&record.bot_id, ended, |stored| {
            copy_lifecycle(record, stored);
        })
    }

    async fn ensure_running_locked(&self, bot_id: &str) -> Result<BotRecord> {
        let deadline = Instant::now() + self.operation_budget;
        let mut record = self.record(bot_id)?;
        // A relay-configured wake makes sure the bot's pause token is
        // minted and its secret written before anything else runs; a
        // relay whose host the sandbox's rules do not carry gets its
        // rule pushed below.
        let relay_host = self.relay_settings().await.rule_host();
        self.ensure_pause_token(&mut record, relay_host.as_deref())
            .await?;
        let prior_running_sandbox = (record.status == BotStatus::Running)
            .then(|| record.sandbox_id.clone())
            .flatten();
        let woken = match self.resolve_existing(&mut record).await? {
            Some(sandbox) => {
                // Refresh expiring/expired owner logins (including MCP OAuth
                // access tokens) before resuming the sandbox so platform
                // secrets begin propagating across the resume and bootstrap
                // window.
                self.refresh_logins(&record).await;
                let in_place_restart =
                    prior_running_sandbox.as_deref() == Some(sandbox.id.as_str());
                let woken = self
                    .wake(&mut record, sandbox, in_place_restart, deadline)
                    .await?;
                if woken.is_none() {
                    lose_sandbox(&mut record);
                }
                woken
            }
            None => None,
        };
        let reused = woken.is_some();
        let sandbox = match woken {
            Some(sandbox) => sandbox,
            None => self.acquire_new(&mut record, deadline).await?,
        };
        record.sandbox_id = Some(sandbox.id.clone());
        record.status = BotStatus::Running;
        record = self.commit(&record)?;
        // A reused sandbox whose rules predate a change gets fresh ones
        // before the bootstrap writes the guest files that match them:
        // the relay's pause rule (without it every pause request would
        // authenticate with the placeholder and fail), and the sandbox
        // API rule a bot spawned before that rule reached every bot
        // never carried (without it the guest's prime CLI config, which
        // the bootstrap writes, would send a placeholder nobody
        // replaces). A sandbox this wake created already carries the
        // fresh rules. A failed push leaves the stale marker, so the
        // next wake retries.
        let mut logins_changed = false;
        let prime_rule_due = reused
            && !record.prime_rule
            && self
                .bots_prime()
                .await
                .is_ok_and(|prime| prime.bots_key.is_some());
        if (relay_host.is_some() && record.pause_rule_host != relay_host && reused)
            || prime_rule_due
        {
            let previous_logins = record.logins.clone();
            // Best effort, like the registration: a credentials failure
            // must not block the wake (the sandbox keeps its old rules
            // and stays usable); the stale marker makes the next wake
            // retry the push.
            if let Err(error) = self.push_relay_rules(&mut record, &sandbox).await {
                eprintln!(
                    "pa-daemon: bots: {}: the relay rules push failed: {error:#}",
                    record.name
                );
            } else if record.logins != previous_logins {
                record = self.commit(&record)?;
                logins_changed = true;
            }
        }
        // Start the periodic login refresher once the bot is committed as
        // Running; if `push_relay_rules` changed the bot's login set, refresh
        // the updated logins too.
        if logins_changed {
            self.refresh_logins(&record).await;
        } else if !record.logins.is_empty() {
            self.watch_logins();
        }
        self.install_and_bootstrap(&mut record, reused, deadline)
            .await?;
        self.commit(&record)
    }

    /// Make sure the bot's pause token is minted and its platform
    /// secret written, once: a fresh mint, or an existing token whose
    /// secret the platform does not hold (a relay configured only after
    /// the token's record). The record keeps a token only once the
    /// write succeeded, and persists just that field at once, so a
    /// spawn that fails below leaves the registry a token its cleanup
    /// can find. A write that fails against a PROVEN absence drops the
    /// token — no rule is armed for a secret the platform does not
    /// hold — while a token the listing could not rule out stays: the
    /// failure may be transient, and the next wake retries.
    async fn ensure_pause_token(
        &self,
        record: &mut BotRecord,
        relay_host: Option<&str>,
    ) -> Result<()> {
        if relay_host.is_none() {
            return Ok(());
        }
        let name = pause_secret_name(&record.bot_id);
        let token = record
            .pause_token
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        // `None` means the listing itself failed: the secret's presence
        // stays unknown, so the write below decides.
        let listed = if record.pause_token.is_some() {
            self.platform.secret_present(&name).await
        } else {
            None
        };
        if listed == Some(true) {
            return Ok(());
        }
        match retry(|| {
            self.platform
                .put_secret(&name, &token, "Prime Agent bot relay pause token")
        })
        .await
        {
            Ok(()) => {
                record.pause_token = Some(token);
                // Only the token: the stored record may hold updates (a
                // turn time, an adopted model) this working copy
                // predates.
                self.update(&record.bot_id, |stored| {
                    stored.pause_token.clone_from(&record.pause_token);
                })?;
            }
            Err(error) => {
                eprintln!(
                    "pa-daemon: bots: {}: the relay pause token could not be stored: {error}",
                    record.name
                );
                if listed == Some(false) {
                    record.pause_token = None;
                }
            }
        }
        Ok(())
    }

    /// Push `record`'s fresh credentials — the relay pause rule included —
    /// to its running sandbox, and follow the logins the new rules carry.
    /// The record marks the relay host the pushed rules carry, so the
    /// next wake pushes only when it changes again.
    async fn push_relay_rules(&self, record: &mut BotRecord, sandbox: &BotSandbox) -> Result<()> {
        let (credentials, logins, relay_host) =
            self.guest_credentials(record, record.github).await?;
        retry(|| {
            self.platform
                .set_network_rules(&sandbox.id, &credentials.network_rules)
        })
        .await?;
        record.logins = logins;
        record.pause_rule_host = relay_host;
        record.prime_rule = credentials
            .network_rules
            .contains_key(&super::credentials::sandbox_api_host());
        Ok(())
    }

    /// The bot's live sandbox: the cached id when it is live, else the
    /// newest live labeled sandbox (deleting the others).
    async fn resolve_existing(&self, record: &mut BotRecord) -> Result<Option<BotSandbox>> {
        let mut lost = false;
        if let Some(sandbox_id) = record.sandbox_id.clone() {
            match retry(|| self.platform.get(&sandbox_id)).await {
                Ok(sandbox) if !sandbox.status.is_terminal() => {
                    if record.status == BotStatus::Running && sandbox.status != BotStatus::Running {
                        record.status = sandbox.status;
                        *record = self.commit_observed(record).await?;
                    }
                    return Ok(Some(sandbox));
                }
                Ok(sandbox) if sandbox.status == BotStatus::Error => {
                    retry(|| self.platform.delete(&sandbox_id)).await?;
                    lose_sandbox(record);
                    lost = true;
                }
                Ok(_) | Err(PlatformError::NotFound(_)) => {
                    lose_sandbox(record);
                    lost = true;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let label = bot_label(&record.bot_id);
        let mut live: Vec<BotSandbox> = retry(|| self.platform.list(&label))
            .await?
            .into_iter()
            .filter(|sandbox| !sandbox.status.is_terminal() && sandbox.labels.contains(&label))
            .collect();
        sort_newest_first(&mut live);
        for extra in live.iter().skip(1) {
            eprintln!(
                "pa-daemon: bot {}: deleting duplicate sandbox {}",
                record.bot_id, extra.id
            );
            retry(|| self.platform.delete(&extra.id)).await?;
        }
        let found = live.into_iter().next();
        match &found {
            Some(sandbox) => {
                record.sandbox_id = Some(sandbox.id.clone());
                let was_running = self
                    .get(&record.bot_id)
                    .is_some_and(|current| current.status == BotStatus::Running);
                if was_running && sandbox.status != BotStatus::Running {
                    record.status = sandbox.status;
                    *record = self.commit_observed(record).await?;
                }
            }
            // No sandbox runs the bot: a running interval ended off-process.
            None if lost => *record = self.commit_observed(record).await?,
            None => {}
        }
        Ok(found)
    }

    /// Bring an existing sandbox to `Running`; `None` when it died, or a
    /// paused one whose unrestorable pause a durable checkpoint replaced.
    async fn wake(
        &self,
        record: &mut BotRecord,
        sandbox: BotSandbox,
        in_place_restart: bool,
        deadline: Instant,
    ) -> Result<Option<BotSandbox>> {
        match sandbox.status {
            BotStatus::Running => Ok(Some(sandbox)),
            BotStatus::Paused => self.resume_until_running(record, &sandbox, deadline).await,
            // A restore a previous wake left behind gets the same
            // per-restore cap as a fresh one, so one stuck retained
            // restore cannot hold every wake for the whole budget. Only
            // a bot with a checkpoint lands here: without one, the
            // `Creating` sandbox below is a cold boot and keeps the full
            // budget.
            BotStatus::Creating if record.checkpoint_id.is_some() && !in_place_restart => {
                let started = Instant::now();
                let attempt_deadline = deadline.min(started + self.checkpoint_restore_timeout);
                match self
                    .poll_until_running(&sandbox.id, attempt_deadline)
                    .await?
                {
                    PollOutcome::Running(running) => Ok(Some(running)),
                    PollOutcome::Ended => Ok(None),
                    // The wake budget, not the restore's own cap, ends
                    // this poll: the budget is the earlier deadline, so
                    // the restore may still be booting and stays recorded
                    // for the next wake instead of being deleted under a
                    // cap it never reached.
                    PollOutcome::TimedOut
                        if deadline < started + self.checkpoint_restore_timeout =>
                    {
                        Err(anyhow!(
                            "bot sandbox {} did not run within the operation budget",
                            sandbox.id
                        ))
                    }
                    PollOutcome::TimedOut => {
                        let checkpoint = record.checkpoint_id.clone().unwrap_or_default();
                        match self
                            .abandon_stuck_restore(record, &sandbox.id, &checkpoint, started)
                            .await?
                        {
                            Some(running) => Ok(Some(running)),
                            None => Ok(None),
                        }
                    }
                }
            }
            _ => match self.poll_until_running(&sandbox.id, deadline).await? {
                PollOutcome::Running(running) => Ok(Some(running)),
                PollOutcome::Ended => Ok(None),
                PollOutcome::TimedOut => Err(anyhow!(
                    "bot sandbox {} did not run within the operation budget",
                    sandbox.id
                )),
            },
        }
    }

    async fn resume_until_running(
        &self,
        record: &mut BotRecord,
        sandbox: &BotSandbox,
        deadline: Instant,
    ) -> Result<Option<BotSandbox>> {
        let mut baseline = match retry(|| self.platform.resume(&sandbox.id)).await {
            Ok(resumed) if resumed.status == BotStatus::Running => return Ok(Some(resumed)),
            Ok(resumed) => resumed.error_message,
            Err(error) => return self.resume_error(record, sandbox, error).await,
        };
        let mut retried = false;
        let started = Instant::now();
        // A resume the platform accepted but never finishes must not hold
        // the wake until the whole budget expires: past this cap the
        // paused sandbox is traded for its verified durable checkpoint,
        // exactly like a resume the platform refused.
        let resume_deadline = deadline.min(started + self.resume_stuck_timeout);
        loop {
            let current = match self.platform.get(&sandbox.id).await {
                Ok(current) => current,
                Err(PlatformError::NotFound(_)) => return Ok(None),
                Err(
                    PlatformError::Transient(_)
                    | PlatformError::ServiceUnavailable(_)
                    | PlatformError::Conflict(_),
                ) => {
                    // A lookup that keeps failing cannot show progress
                    // either: the stuck-resume cap bounds this arm too,
                    // and a status that stays unknown never deletes the
                    // sandbox — the error surfaces and the next wake
                    // retries.
                    if Instant::now() >= resume_deadline {
                        let elapsed = started.elapsed().as_secs_f32();
                        bail!(
                            "bot sandbox {} did not answer within {elapsed:.1}s of its resume",
                            sandbox.id
                        );
                    }
                    sleep_poll(started, deadline).await?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            match current.status {
                BotStatus::Running => return Ok(Some(current)),
                status if status.is_terminal() => return Ok(None),
                BotStatus::Paused
                    if current.error_message.is_some() && current.error_message != baseline =>
                {
                    if retried {
                        // The platform accepted two resumes and the sandbox
                        // still sits paused on the failure: the pause is
                        // unrestorable here too. A verified durable
                        // checkpoint trades the stuck sandbox for a fresh
                        // restore; without one the error stands, so no
                        // state is ever lost.
                        let error = anyhow!(
                            "bot sandbox {} did not resume: {}",
                            sandbox.id,
                            current.error_message.unwrap_or_default()
                        );
                        return self
                            .fall_back_to_durable_checkpoint(record, sandbox, error)
                            .await;
                    }
                    retried = true;
                    // The retry's failure gets the same verdict as the
                    // first resume's: a refused one falls back too.
                    let again = match retry(|| self.platform.resume(&sandbox.id)).await {
                        Ok(again) => again,
                        Err(error) => return self.resume_error(record, sandbox, error).await,
                    };
                    if again.status == BotStatus::Running {
                        return Ok(Some(again));
                    }
                    baseline = again.error_message;
                }
                _ => {}
            }
            // The sandbox sits in a non-terminal state the resume never
            // finishes (`Paused` with no failure, the accepted 202 that
            // goes nowhere): past the cap it gets the same trade a
            // refused resume gets. [`fall_back_to_durable_checkpoint`]
            // deletes it only once the newest checkpoint is verified
            // durable, so a still-uploading one keeps the sandbox.
            if Instant::now() >= resume_deadline {
                let elapsed = started.elapsed().as_secs_f32();
                eprintln!(
                    "pa-daemon: bot {}: resume stuck in {} after {elapsed:.1}s; checking durable \
                     checkpoint fallback",
                    record.bot_id,
                    current.status.as_str()
                );
                let error = anyhow!(
                    "bot sandbox {} did not resume within {elapsed:.1}s",
                    sandbox.id
                );
                return self
                    .fall_back_to_durable_checkpoint(record, sandbox, error)
                    .await;
            }
            sleep_poll(started, deadline).await?;
        }
    }

    /// A resume error's verdict, the first resume's and the in-loop
    /// retry's alike: the sandbox is gone on `NotFound`, the pause is
    /// unrestorable when the platform refused the resume on every retry
    /// (HTTP 503: no node can restore the pause, or none with the
    /// capacity) and a verified durable checkpoint trades the stuck
    /// sandbox for a fresh restore, and the error itself otherwise.
    async fn resume_error(
        &self,
        record: &mut BotRecord,
        sandbox: &BotSandbox,
        error: PlatformError,
    ) -> Result<Option<BotSandbox>> {
        match error {
            PlatformError::NotFound(_) => Ok(None),
            error @ PlatformError::ServiceUnavailable(_) => {
                let error = anyhow!(error).context("resume bot sandbox");
                self.fall_back_to_durable_checkpoint(record, sandbox, error)
                    .await
            }
            error => Err(error).context("resume bot sandbox"),
        }
    }

    /// Replace a paused sandbox whose pause cannot be restored with a
    /// fresh restore from a verified durable checkpoint. `Ok(None)` when
    /// the trade happened — the caller loses the sandbox and
    /// [`Self::acquire_new`] rebuilds it from the checkpoint — and the
    /// original `error` unchanged when it cannot: without a verified
    /// checkpoint the paused sandbox is the only copy of the bot's
    /// state, so it stays and the resume failure surfaces.
    async fn fall_back_to_durable_checkpoint(
        &self,
        record: &mut BotRecord,
        sandbox: &BotSandbox,
        error: anyhow::Error,
    ) -> Result<Option<BotSandbox>> {
        let Some(checkpoint) = self.verified_durable_checkpoint(record).await else {
            return Err(error);
        };
        eprintln!(
            "pa-daemon: bot {}: resume failed ({error:#}); falling back to durable checkpoint \
             restore from {checkpoint}",
            record.name
        );
        // The resume may have finished while the checkpoint was verified:
        // a sandbox that reached Running is the wake's answer, not
        // something to trade away — deleting it would restore an older
        // checkpoint and discard the work the resume just did.
        match self.platform.get(&sandbox.id).await {
            Ok(current) if current.status == BotStatus::Running => return Ok(Some(current)),
            Ok(_) | Err(PlatformError::NotFound(_)) => {}
            Err(error) => {
                return Err(error).context("check the sandbox before the checkpoint fallback")
            }
        }
        // That look narrows the race to the single call between it and
        // the delete below. The platform offers no conditional delete,
        // so a resume finishing exactly inside that window can still be
        // traded — the same residue every delete-then-restore fallback
        // here carries; only a platform-side conditional transition can
        // close it.
        // The checkpoint outlives the sandbox, so the stuck one can go; a
        // missing one already did. A delete that still fails keeps the
        // sandbox and fails the wake: a second live sandbox beside the
        // stuck one would leak and collide, and the next wake retries.
        match retry(|| self.platform.delete(&sandbox.id)).await {
            Ok(()) | Err(PlatformError::NotFound(_)) => Ok(None),
            Err(error) => Err(error).context("delete the paused sandbox that cannot resume"),
        }
    }

    /// The checkpoint a stuck paused sandbox can be traded for: the
    /// newest one the platform reports for the bot, once it is durable —
    /// the paused state is then safely captured — and its metadata query,
    /// the one the restore itself runs, answers it. `None` when the
    /// newest is still uploading, a listing or query fails, or nothing
    /// exists: the paused sandbox then holds the only copy of the newest
    /// state, so it is never deleted.
    async fn verified_durable_checkpoint(&self, record: &mut BotRecord) -> Option<String> {
        self.prefer_platform_checkpoint(record).await;
        let label = bot_label(&record.bot_id);
        let listed = retry(|| self.platform.list_checkpoints(&label))
            .await
            .ok()?;
        let mut newest: Option<&BotCheckpoint> = None;
        for checkpoint in &listed {
            if newest.is_none_or(|found| checkpoint_millis(checkpoint) >= checkpoint_millis(found))
            {
                newest = Some(checkpoint);
            }
        }
        let newest = newest?;
        if newest.failed {
            eprintln!(
                "pa-daemon: bot {}: the newest checkpoint {} failed; the paused \
                 sandbox keeps its state",
                record.bot_id, newest.id
            );
            return None;
        }
        // A newest checkpoint still uploading means the paused sandbox
        // holds the only copy of the state it froze: trading it would
        // abort the upload and roll the bot back, so an older durable
        // checkpoint never justifies the delete.
        if !newest.durable {
            eprintln!(
                "pa-daemon: bot {}: the newest checkpoint {} is still uploading; the paused \
                 sandbox keeps its state",
                record.bot_id, newest.id
            );
            return None;
        }
        // The listing says durable; the metadata query the restore runs
        // must agree, or nothing is proven.
        match self.platform.durable_checkpoint(&newest.id).await {
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bot {}: the checkpoint {} could not be verified: {error}",
                    record.bot_id, newest.id
                );
                return None;
            }
        }
        // The verified checkpoint becomes the restore head, so the
        // restore this delete pays for starts from it even when the next
        // checkpoint listing fails.
        self.promote_checkpoint(record, &newest.id);
        Some(newest.id.clone())
    }

    async fn poll_until_running(&self, sandbox_id: &str, deadline: Instant) -> Result<PollOutcome> {
        let started = Instant::now();
        loop {
            match self.platform.get(sandbox_id).await {
                Ok(current) if current.status == BotStatus::Running => {
                    return Ok(PollOutcome::Running(current))
                }
                Ok(current) if current.status.is_terminal() => return Ok(PollOutcome::Ended),
                Err(PlatformError::NotFound(_)) => return Ok(PollOutcome::Ended),
                Ok(_)
                | Err(
                    PlatformError::Transient(_)
                    | PlatformError::ServiceUnavailable(_)
                    | PlatformError::Conflict(_),
                ) => {}
                Err(error) => return Err(error.into()),
            }
            // The deadline expiring is an outcome, not an error: a
            // restore stuck past its own cap wants the caller's
            // delete-and-fall-back path, which a poll error cannot ask
            // for without looking like a platform fault.
            if Instant::now() >= deadline {
                return Ok(PollOutcome::TimedOut);
            }
            sleep_poll(started, deadline).await?;
        }
    }

    async fn poll_until_paused(&self, sandbox: &BotSandbox, deadline: Instant) -> Result<()> {
        let started = Instant::now();
        loop {
            let current = retry(|| self.platform.get(&sandbox.id)).await?;
            match current.status {
                BotStatus::Paused => return Ok(()),
                status if status.is_terminal() => {
                    bail!("bot sandbox {} ended while pausing", sandbox.id)
                }
                BotStatus::Running
                    if current.error_message.is_some()
                        && current.error_message != sandbox.error_message =>
                {
                    bail!(
                        "bot sandbox {} did not pause: {}",
                        sandbox.id,
                        current.error_message.unwrap_or_default()
                    );
                }
                _ => {}
            }
            sleep_poll(started, deadline).await?;
        }
    }

    /// Make the platform's newest durable checkpoint for the bot the
    /// restore head. An outside pause (the relay's self-pause) freezes
    /// checkpoints this daemon never records, so when the sandbox later
    /// ends the recorded head may be stale, and a restore from it would
    /// roll the bot back. A failed or empty query leaves the record
    /// alone, and so does a head that is still uploading and newer than
    /// the winner: that head keeps its place and the winner joins the
    /// older list behind it. The winner is recorded without pruning, so
    /// a failed restore keeps the older ones to fall back to; the
    /// successful restore prunes what it supersedes.
    async fn prefer_platform_checkpoint(&self, record: &mut BotRecord) {
        let label = bot_label(&record.bot_id);
        let listed = match retry(|| self.platform.list_checkpoints(&label)).await {
            Ok(listed) => listed,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bot {}: checkpoint list failed ({error}); using the recorded ones",
                    record.bot_id
                );
                return;
            }
        };
        let mut newest: Option<&BotCheckpoint> = None;
        for checkpoint in &listed {
            if !checkpoint.durable {
                continue;
            }
            if newest.is_none_or(|found| checkpoint_millis(checkpoint) > checkpoint_millis(found)) {
                newest = Some(checkpoint);
            }
        }
        let Some(newest) = newest else {
            return;
        };
        if record.checkpoint_id.as_deref() == Some(newest.id.as_str()) {
            return;
        }
        // A pending head may still be uploading and hold newer state than
        // the newest durable checkpoint: it stays the head, and the winner
        // joins the older list behind it. The head is never demoted to
        // where prune would delete it, and the wake still restores from
        // the winner.
        let head_pending_newer = record
            .checkpoint_id
            .as_deref()
            .and_then(|head| listed.iter().find(|checkpoint| checkpoint.id == head))
            .is_some_and(|head| {
                !head.durable && checkpoint_millis(head) >= checkpoint_millis(newest)
            });
        if head_pending_newer {
            if !record.older_checkpoint_ids.contains(&newest.id) {
                // Insert at the chronological position: a pending snapshot
                // already in the list may be newer in time, and the list
                // must stay oldest-first or a later prune mistakes that
                // newer pending one for an older stale one.
                let millis = checkpoint_millis(newest);
                let position = record
                    .older_checkpoint_ids
                    .iter()
                    .position(|id| {
                        listed
                            .iter()
                            .find(|checkpoint| checkpoint.id == *id)
                            .is_some_and(|checkpoint| checkpoint_millis(checkpoint) > millis)
                    })
                    .unwrap_or(record.older_checkpoint_ids.len());
                record
                    .older_checkpoint_ids
                    .insert(position, newest.id.clone());
                if let Err(error) = self.commit(record) {
                    eprintln!(
                        "pa-daemon: bot {}: could not record the newest platform checkpoint: {error:#}",
                        record.bot_id
                    );
                }
            }
            return;
        }
        // The winner may already sit in the older list (the recorded head
        // never became durable): it must exist once, as the head.
        self.promote_checkpoint(record, &newest.id);
    }

    /// Record `winner` as the restore head, the old head joining the
    /// older list behind it. The winner is recorded without pruning: the
    /// restore may still fail and fall back to the older ones, so they
    /// must outlive it. The successful restore prunes what it supersedes.
    fn promote_checkpoint(&self, record: &mut BotRecord, winner: &str) {
        if record.checkpoint_id.as_deref() == Some(winner) {
            return;
        }
        record.older_checkpoint_ids.retain(|id| id != winner);
        if let Some(old) = record.checkpoint_id.replace(winner.to_string()) {
            record.older_checkpoint_ids.push(old);
        }
        if let Err(error) = self.commit(record) {
            eprintln!(
                "pa-daemon: bot {}: could not record the newest platform checkpoint: {error:#}",
                record.bot_id
            );
        }
    }

    /// The checkpoints a restore tries, newest first: every durable one
    /// the platform lists for the bot — the relay's self-pause freezes
    /// some this daemon never records, and they are newer than the
    /// recorded ones — then the recorded ones the listing missed (likely
    /// already deleted; the metadata query skips them). The recorded
    /// head keeps the first slot even while pending: it may hold state
    /// newer than every durable checkpoint, and the restore skips it
    /// through its metadata query without losing its place. A head the
    /// listing proves older than the newest durable checkpoint keeps no
    /// first slot: it re-enters at its chronological place, pending or
    /// not. Capped, so a pathological run cannot spend the whole budget
    /// walking candidates.
    ///
    /// Also returns every listed checkpoint's creation time by id, from
    /// the full listing rather than the capped candidate list: a
    /// successful restore prunes the recorded checkpoints older than
    /// it, and the cap must not hide a recorded one's age.
    async fn restore_candidates(
        &self,
        record: &BotRecord,
    ) -> (Vec<RestoreCandidate>, HashMap<String, u64>) {
        let label = bot_label(&record.bot_id);
        let listed = match retry(|| self.platform.list_checkpoints(&label)).await {
            Ok(listed) => listed,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bot {}: checkpoint list failed ({error}); using the recorded ones",
                    record.bot_id
                );
                Vec::new()
            }
        };
        let millis: HashMap<String, u64> = listed
            .iter()
            .map(|checkpoint| (checkpoint.id.clone(), checkpoint_millis(checkpoint)))
            .collect();
        let mut durable: Vec<&BotCheckpoint> = listed
            .iter()
            .filter(|checkpoint| checkpoint.durable)
            .collect();
        // Newest first, the listing's own order breaking ties, so an
        // intermediate outside pause is tried before the much older
        // recorded ones.
        durable.sort_by_key(|checkpoint| std::cmp::Reverse(checkpoint_millis(checkpoint)));
        let mut candidates: Vec<RestoreCandidate> = Vec::new();
        // A head held back below, to re-enter at its chronological place.
        let mut held_back_head: Option<(&str, u64)> = None;
        if let Some(head) = &record.checkpoint_id {
            // The head keeps the first slot only while its age is unknown
            // or it is not older than the listing's newest durable
            // checkpoint: a head this listing proves older — a promotion
            // that did not land, or a listing that changed between the
            // two calls — must not jump the queue and roll the bot back
            // past a newer durable checkpoint. Held back, it re-enters
            // below at its chronological place.
            let head_millis = listed_millis(&listed, head);
            let older_than_newest = head_millis.is_some_and(|millis| {
                durable
                    .first()
                    .is_some_and(|newest| millis < checkpoint_millis(newest))
            });
            if !older_than_newest {
                push_candidate(&mut candidates, head, head_millis);
            } else if let Some(millis) = head_millis {
                held_back_head = Some((head, millis));
            }
        }
        for checkpoint in durable {
            push_candidate(
                &mut candidates,
                &checkpoint.id,
                Some(checkpoint_millis(checkpoint)),
            );
        }
        // The loop above re-enters a held-back head only when the head
        // itself is durable; a pending one — a snapshot the listing
        // dates but never finished uploading — would leave the walk for
        // good, and a failed newer restore would roll the bot back past
        // it. It goes back at its chronological place; the walk's
        // metadata query skips it while it stays pending.
        if let Some((head, millis)) = held_back_head {
            if !candidates.iter().any(|candidate| candidate.id == head) {
                let position = candidates
                    .iter()
                    .position(|candidate| candidate.millis.is_some_and(|found| found < millis))
                    .unwrap_or(candidates.len());
                candidates.insert(
                    position,
                    RestoreCandidate {
                        id: head.to_string(),
                        millis: Some(millis),
                    },
                );
            }
        }
        for id in record.older_checkpoint_ids.iter().rev() {
            push_candidate(&mut candidates, id, listed_millis(&listed, id));
        }
        candidates.truncate(MAX_RESTORE_CANDIDATES);
        (candidates, millis)
    }

    /// A new sandbox: restored from the newest durable checkpoint the
    /// platform reports for the bot (an outside pause may have frozen
    /// some this daemon never recorded), else from the recorded ones,
    /// else booted from the image. A restore that may still be booting
    /// keeps the checkpoint and fails, so the next wake finds that
    /// sandbox; one stuck past its own cap is deleted and the
    /// next-older candidate tried in the same wake.
    async fn acquire_new(&self, record: &mut BotRecord, deadline: Instant) -> Result<BotSandbox> {
        self.prefer_platform_checkpoint(record).await;
        let (candidates, millis) = self.restore_candidates(record).await;
        for candidate in &candidates {
            // A candidate created with the budget already spent would be
            // deleted as timed out before it could finish booting: stop
            // instead, and let the next wake restore from the head.
            if Instant::now() >= deadline {
                bail!(
                    "bot {} exhausted the operation budget before restoring a checkpoint",
                    record.name
                );
            }
            // The checkpoint's own metadata sets the restore mode: one a
            // pause froze holds memory and restores only with it.
            let Some(meta) = retry(|| self.platform.durable_checkpoint(&candidate.id)).await?
            else {
                continue;
            };
            match self.create(record, Some(&meta), deadline).await {
                Ok(sandbox) => {
                    // The restore succeeded: everything older than it is
                    // superseded. A promotion defers its prune to here,
                    // because the restore may fall back past the newest
                    // durable one; a bot paused only by its guest never
                    // prunes on its own.
                    if let Err(error) = self.prune_before(record, candidate, &millis).await {
                        eprintln!(
                            "pa-daemon: bot {}: checkpoint prune failed: {error:#}",
                            record.bot_id
                        );
                    }
                    return Ok(sandbox);
                }
                // The restore may exist (still booting, or its create reply was
                // lost): keep the checkpoint and let the next wake find it.
                Err(error) if record.sandbox_id.is_some() || is_transient(&error) => {
                    return Err(error)
                }
                Err(error) => {
                    eprintln!(
                        "pa-daemon: bot {}: checkpoint restore failed: {error:#}",
                        record.bot_id
                    );
                }
            }
        }
        // A bot that already had a session never cold-boots from the
        // image behind this point: a fresh sandbox would open a new,
        // empty session, and the owner would keep talking to a blank bot
        // that lost its transcript and its work. The initial spawn (no
        // session yet) still cold-boots here.
        if record.guest_session_file.is_some() || !record.guest_session_id.is_empty() {
            bail!(
                "bot {} lost its sandbox and no checkpoint could be restored; delete and \
                 respawn it to start fresh",
                record.name
            );
        }
        self.create(record, None, deadline).await
    }

    async fn create(
        &self,
        record: &mut BotRecord,
        checkpoint: Option<&BotCheckpoint>,
        deadline: Instant,
    ) -> Result<BotSandbox> {
        let source = match checkpoint {
            // A memory restore is its own source, so it gets its own
            // idempotency key: after the disk form of the same checkpoint
            // was refused, the platform must not replay that refusal.
            Some(checkpoint) if checkpoint.has_memory => {
                format!("ckpt:mem:{}", checkpoint.id)
            }
            Some(checkpoint) => format!("ckpt:disk:{}", checkpoint.id),
            None => format!("img:{}", self.image),
        };
        let (credentials, logins, relay_host) =
            self.guest_credentials(record, record.github).await?;
        record.logins = logins;
        // The created sandbox's rules are the fresh credentials'; mark
        // the relay host and the sandbox API rule they carry, so a later
        // wake pushes only when something changes.
        record.pause_rule_host = relay_host;
        record.prime_rule = credentials
            .network_rules
            .contains_key(&super::credentials::sandbox_api_host());
        let owner = &record.owner_session_id;
        let mut labels = vec![
            BOT_LABEL.to_string(),
            bot_label(&record.bot_id),
            owner_label(owner),
        ];
        if let Some(parent) = &record.parent_bot_id {
            labels.push(super::parent_label(parent));
        }
        if record.bots {
            labels.push(super::BOTS_LABEL.to_string());
        }
        if record.github {
            labels.push(GITHUB_LABEL.to_string());
        }
        // The size rides a label too, so a registry rebuilt from labels
        // recovers a sized spawn's size.
        if let Some(cpu) = record.cpu {
            labels.push(super::cpu_label(cpu));
        }
        if let Some(memory_gb) = record.memory_gb {
            labels.push(super::memory_label(memory_gb));
        }
        labels.extend(record.logins.iter().map(|provider| login_label(provider)));
        let request = BotCreate {
            name: record.name.clone(),
            image: self.image.clone(),
            labels,
            idempotency_key: idempotency_key(&record.bot_id, record.generation, &source),
            checkpoint_id: checkpoint.map(|checkpoint| checkpoint.id.clone()),
            // A checkpoint with memory continues from the paused state; a
            // disk one cold-boots. The create's fresh rules and labels
            // reach the restored sandbox either way (verified against the
            // platform), so no egress-policy push follows.
            restore_memory: checkpoint
                .filter(|checkpoint| checkpoint.has_memory)
                .map(|_| true),
            network_rules: credentials.network_rules.clone(),
            cpu: record.cpu,
            memory_gb: record.memory_gb,
            restart_policy: Some("always".to_string()),
            checkpoint_interval_minutes: Some(BOT_CHECKPOINT_INTERVAL_MINUTES),
            checkpoint_retention: Some(BOT_CHECKPOINT_RETENTION),
        };
        let created = match retry_create(|| self.platform.create(&request)).await {
            Ok(created) => created,
            // The checkpoint held memory after all (its metadata said it
            // did not): restore it with its memory under the memory key.
            // The refusal is permanent and surfaces from any attempt, so
            // this runs whether the disk create failed at once or after
            // a transient fault.
            Err(error) if request.restore_memory.is_none() && refuses_disk_restore(&error) => {
                let Some(checkpoint) = checkpoint else {
                    return Err(error.into());
                };
                let memory_source = format!("ckpt:mem:{}", checkpoint.id);
                let mut memory = request.clone();
                memory.restore_memory = Some(true);
                memory.idempotency_key =
                    idempotency_key(&record.bot_id, record.generation, &memory_source);
                retry_create(|| self.platform.create(&memory)).await?
            }
            Err(error) => return Err(error.into()),
        };
        record.pending_guest = Some(credentials);
        record.sandbox_id = Some(created.id.clone());
        record.status = created.status;
        *record = self.commit(record)?;
        if created.status == BotStatus::Running {
            return Ok(created);
        }
        // One checkpoint restore gets its own cap, inside the wake's
        // budget: a restore stuck `Creating` past it is deleted and the
        // next-older durable checkpoint tried, instead of burning the
        // whole budget on one hang. A timeout the wake budget causes,
        // before the cap, keeps the sandbox for the next wake. A cold
        // image boot keeps the full budget: it has no checkpoint to
        // fall back to.
        let attempt_started = Instant::now();
        let attempt_deadline = if checkpoint.is_some() {
            deadline.min(attempt_started + self.checkpoint_restore_timeout)
        } else {
            deadline
        };
        let outcome = self
            .poll_until_running(&created.id, attempt_deadline)
            .await?;
        match outcome {
            PollOutcome::Running(running) => Ok(running),
            // A cold image boot has nothing to fall back to: the ended
            // sandbox is deleted and the wake fails, and a timeout
            // surfaces like any other budget expiry.
            PollOutcome::Ended if checkpoint.is_none() => {
                retry(|| self.platform.delete(&created.id)).await?;
                lose_sandbox(record);
                *record = self.commit(record)?;
                bail!("bot sandbox {} ended before it ran", created.id)
            }
            PollOutcome::TimedOut if checkpoint.is_none() => bail!(
                "bot sandbox {} did not run within the operation budget",
                created.id
            ),
            // The wake budget, not the restore's own cap, ends this
            // poll: the budget is the earlier deadline, so the sandbox
            // may still be booting and stays recorded with its
            // checkpoint; the next wake finds it `Creating`.
            PollOutcome::TimedOut
                if deadline < attempt_started + self.checkpoint_restore_timeout =>
            {
                bail!(
                    "bot sandbox {} did not run within the operation budget",
                    created.id
                )
            }
            // A checkpoint restore whose sandbox died, or one that sat
            // `Creating` past its cap: one more look before the attempt
            // is abandoned, in case it reached `Running` between the
            // poll's last look and its verdict.
            PollOutcome::Ended | PollOutcome::TimedOut => {
                let checkpoint_id = checkpoint
                    .map(|checkpoint| checkpoint.id.clone())
                    .unwrap_or_default();
                // The stuck attempt is gone and the error is not
                // transient: the caller walks on to the next-older
                // candidate in this same wake.
                match self
                    .abandon_stuck_restore(record, &created.id, &checkpoint_id, attempt_started)
                    .await?
                {
                    Some(running) => Ok(running),
                    None => bail!(
                        "bot sandbox {} did not finish restoring checkpoint {checkpoint_id} \
                         within {:.1}s",
                        created.id,
                        attempt_started.elapsed().as_secs_f32()
                    ),
                }
            }
        }
    }

    /// Abandon a restore whose sandbox never ran: one final look — it
    /// may have just started — then delete (a `NotFound` already did),
    /// drop its queued guest auth, lose the sandbox, and commit.
    /// `Ok(Some)` returns a sandbox that reached `Running` after all;
    /// `Ok(None)` abandoned the attempt, so the caller walks on to the
    /// next-older candidate; `Err` keeps the sandbox recorded: a failed
    /// lookup cannot tell a live restore from a stuck one, and a failed
    /// delete must not leave a second live sandbox beside it.
    async fn abandon_stuck_restore(
        &self,
        record: &mut BotRecord,
        sandbox_id: &str,
        checkpoint_id: &str,
        started: Instant,
    ) -> Result<Option<BotSandbox>> {
        let stuck = match self.platform.get(sandbox_id).await {
            Ok(current) if current.status == BotStatus::Running => return Ok(Some(current)),
            Ok(current) => current.status,
            // A sandbox the platform no longer lists cannot have
            // started: the delete below treats its `NotFound` as
            // success.
            Err(PlatformError::NotFound(_)) => BotStatus::Stopped,
            // A failed lookup cannot tell a stuck restore from one that
            // just started: keep the sandbox recorded and fail the wake,
            // so the next wake looks again instead of deleting a live
            // one.
            Err(error) => return Err(error.into()),
        };
        let elapsed = started.elapsed().as_secs_f32();
        eprintln!(
            "pa-daemon: bot {}: checkpoint {checkpoint_id} restore stuck in {} after \
             {elapsed:.1}s; deleting and trying the next-older checkpoint",
            record.bot_id,
            stuck.as_str()
        );
        // A delete that fails keeps the sandbox recorded and fails the
        // wake: a second live sandbox beside the stuck one would leak
        // and collide, and the next wake retries.
        match retry(|| self.platform.delete(sandbox_id)).await {
            Ok(()) | Err(PlatformError::NotFound(_)) => {}
            Err(error) => {
                return Err(error).context("delete the sandbox stuck restoring a checkpoint");
            }
        }
        // The queued guest auth matched only this sandbox's header rules:
        // it goes with the sandbox, or a run of abandoned restores keeps
        // credentials no bootstrap will write.
        record.pending_guest = None;
        lose_sandbox(record);
        *record = self.commit(record)?;
        Ok(None)
    }

    /// Install this binary's version when the guest runs another one, then
    /// start the guest daemon and open the bot session. `same_guest` says
    /// the sandbox is the one the record's last bootstrap ran in (running
    /// or resumed, never recreated): when that bootstrap left this version,
    /// the guest still runs it and the version probe is skipped. The
    /// record's version is only ever one a probe or install confirmed in
    /// its current sandbox: empty at spawn, cleared with a lost sandbox.
    async fn install_and_bootstrap(
        &self,
        record: &mut BotRecord,
        same_guest: bool,
        deadline: Instant,
    ) -> Result<()> {
        let sandbox_id = record.sandbox_id.clone().context("bot has no sandbox")?;
        let local = version::local_version();
        // Resolved per install, not cached at manager creation: a tarball
        // placed next to the binary after the daemon started is used.
        let source = ReleaseSource::resolve();
        let guest_version = if same_guest && record.version == local {
            local.to_string()
        } else {
            self.exec_ready(
                &sandbox_id,
                version::GUEST_VERSION_SCRIPT,
                &BTreeMap::new(),
                None,
                deadline,
            )
            .await?
            .stdout
            .trim()
            .to_string()
        };
        if guest_version != local {
            let install = Install::prepare(local, &source)?;
            let mut env: BTreeMap<String, String> = install.env.into_iter().collect();
            // The install stops a guest daemon that runs another version.
            env.insert(
                "PRIME_AGENT_DAEMON_SOCKET".to_string(),
                super::GUEST_DAEMON_SOCKET.to_string(),
            );
            // The install's own busy re-check (it runs right before the
            // daemon stop, after this side's upload or its download): a
            // turn that started in that window must not be killed.
            env.insert(
                "BOT_DAEMON_SOCKET".to_string(),
                super::GUEST_DAEMON_SOCKET.to_string(),
            );
            env.insert("BOT_SESSION".to_string(), record.guest_session_id.clone());
            env.insert(
                "BOT_PROTOCOL_NAME".to_string(),
                pa_types::daemon::DAEMON_PROTOCOL_NAME.to_string(),
            );
            env.insert(
                "BOT_PROTOCOL_VERSION".to_string(),
                pa_types::daemon::DAEMON_PROTOCOL_VERSION.to_string(),
            );
            // One multipart request carries a local tarball, straight to
            // the guest's durable tarball path, where it stays for a
            // retried attempt and for nested spawns. The exec stream stays
            // as the fallback: a guest whose gateway has no transfer
            // endpoint must still get the build.
            let mut stdin = None;
            if let Some(bytes) = install.tarball.as_deref() {
                let guest_path = version::guest_tarball_path(local);
                match self
                    .upload_tarball(&sandbox_id, local, bytes, deadline)
                    .await
                {
                    Ok(()) => {
                        env.insert("PA_TARBALL_PATH".to_string(), guest_path);
                    }
                    Err(error) => {
                        eprintln!(
                            "pa-daemon: bot {}: tarball upload failed, using the exec stream: {error}",
                            record.name
                        );
                        stdin = Some(bytes);
                    }
                }
            }
            let output = self
                .exec_ready(&sandbox_id, version::INSTALL_SCRIPT, &env, stdin, deadline)
                .await?;
            // The install's own busy re-check refused the daemon stop:
            // a typed error, so the refresh can skip instead of fail.
            if output.exit_code == version::INSTALL_BUSY_EXIT_CODE {
                return Err(InstallBusy.into());
            }
            if let Some(message) = version::install_failure(output.exit_code, local) {
                bail!(message);
            }
            check_exit("install prime-agent in the bot", &output)?;
        }
        record.version = local.to_string();
        let guest_already_local = guest_version == local;
        let agent_dir = self.agent_dir.clone();
        // A record rebuilt from labels carries no git author: fall back to
        // the owner's (`bots.gitIdentity`, else this machine's git author)
        // so a cold boot still commits as the owner. The relay self-pause
        // settings and the bot-list cap ride the same blocking read.
        let missing_identity = record.git_identity.is_none();
        let (factory_enabled, identity, self_pause) = tokio::task::spawn_blocking(move || {
            let settings = pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir);
            let identity = missing_identity
                .then(|| super::github::git_identity(&agent_dir))
                .flatten();
            (
                settings.get_factory_enabled(),
                identity,
                SelfPauseSettings::read(&agent_dir),
            )
        })
        .await
        .context("the factory settings read failed")?;
        if record.git_identity.is_none() {
            record.git_identity = identity;
        }
        // The relay must know the bot's pause token before the guest can
        // ask for its pause; a failure is retried at the next wake.
        self.register_pause_token(&self_pause, record).await;
        let mut env = bootstrap_env(record, &self_pause);
        env.insert(
            "BOT_FACTORY_ENABLED".to_string(),
            factory_enabled.to_string(),
        );
        // A new sandbox gets the auth, MCP entries, and nested context that
        // match its create's header rules, once: the record keeps them until
        // a bootstrap writes them, across a daemon restart. A resumed or
        // reused sandbox keeps what its guest disk holds, except the prime
        // CLI config a rule push this wake made current.
        if let Some(guest) = record.pending_guest.as_ref() {
            if let Some(auth) = &guest.auth_json {
                env.insert("BOT_AUTH_JSON".to_string(), auth.to_string());
            }
            if let Some(servers) = &guest.mcp_servers {
                env.insert("BOT_MCP_SERVERS".to_string(), servers.to_string());
            }
            if let Some(connections) = &guest.mcp_connections {
                env.insert("BOT_MCP_CONNECTIONS".to_string(), connections.to_string());
            }
            // The guest's prime CLI config, present when the sandbox API
            // header rule is active: the placeholder key the platform swaps
            // for the real one outside the VM.
            if let Some(config) = &guest.prime_config_json {
                env.insert("BOT_PRIME_CONFIG".to_string(), config.to_string());
            }
        } else if record.prime_rule {
            // A reused sandbox whose sandbox API rule this wake just pushed
            // gets its guest prime CLI config rewritten to match. Best
            // effort, like the registration: the sandbox's rules are
            // already set.
            if let Some(config) = self
                .guest_credentials(record, false)
                .await
                .ok()
                .and_then(|(credentials, _, _)| credentials.prime_config_json)
            {
                env.insert("BOT_PRIME_CONFIG".to_string(), config.to_string());
            }
        }
        if record.bots {
            // Every bootstrap (spawn, resume, wake) rewrites the guest's
            // minimal nested context: the bot id and the brokered mark.
            let context = super::nested::NestedContext {
                bot_id: record.bot_id.clone(),
                brokered: true,
            };
            env.insert(
                "BOT_NESTED_JSON".to_string(),
                serde_json::to_string(&context)?,
            );
        }
        // A local tarball install keeps its copy in the guest, so a bot
        // that spawns bots installs the same build into its children. A
        // wake that skipped the install (the guest already runs this
        // version) still verifies the copy exists: a sandbox restored
        // from an older checkpoint may have lost it. A bot without the
        // spawns grant never installs children, so it keeps no copy and
        // runs no check; `allow_spawns` checks the copy at grant time.
        if matches!(source, ReleaseSource::LocalTarball(_)) {
            if record.bots && guest_already_local {
                self.ensure_guest_tarball(&sandbox_id, &source, local, deadline)
                    .await?;
            }
            env.insert(
                version::TARBALL_OVERRIDE_ENV.to_string(),
                version::guest_tarball_path(local),
            );
        }
        // The owner's global harness rides into the bot before its daemon
        // boots, and the bot's own refinements merge back. Best effort: a
        // failed sync never blocks the spawn or wake; the next one retries.
        if let Err(error) = self.sync_global_harness(record, deadline).await {
            eprintln!(
                "pa-daemon: bots: {}: the harness sync failed: {error:#}",
                record.name
            );
        }
        let output = self
            .exec_ready(&sandbox_id, BOOTSTRAP_SCRIPT, &env, None, deadline)
            .await?;
        check_exit("start the bot daemon", &output)?;
        record.pending_guest = None;
        let ids: Value = output
            .stdout
            .lines()
            .last()
            .and_then(|line| serde_json::from_str(line).ok())
            .context("the bot bootstrap printed no session ids")?;
        record.guest_session_id = ids["activeSessionId"]
            .as_str()
            .context("the bot bootstrap returned no session id")?
            .to_string();
        let session_file = ids["sessionFile"].as_str().map(str::to_string);
        // A recorded session file that the guest no longer has means the
        // bootstrap opened a new, empty session: the bot's transcript and
        // work were lost with the sandbox that held them. That replacement
        // is never silent.
        if record.guest_session_file.is_some() && record.guest_session_file != session_file {
            eprintln!(
                "pa-daemon: bots: {}: the recorded session file {} is gone; the bootstrap \
                 opened {} instead",
                record.name,
                record.guest_session_file.as_deref().unwrap_or_default(),
                session_file.as_deref().unwrap_or("a new session"),
            );
        }
        record.guest_session_file = session_file;
        Ok(())
    }

    /// Ensure the guest still holds the local-tarball copy a bot that
    /// spawns bots installs its children from: a sandbox restored from
    /// an older checkpoint may have lost it, and the check's digest
    /// catches one it truncated. The check is one guest command; a bad
    /// copy is uploaded again over the gateway transfer endpoint, and
    /// only when that fails does the install script's stdin path
    /// re-stream the tarball (it writes and verifies the durable copy
    /// and skips the install, because the guest already runs this
    /// version).
    async fn ensure_guest_tarball(
        &self,
        sandbox_id: &str,
        source: &ReleaseSource,
        local: &str,
        deadline: Instant,
    ) -> Result<()> {
        let ReleaseSource::LocalTarball(path) = source else {
            return Ok(());
        };
        let guest_path = version::guest_tarball_path(local);
        let bytes = std::fs::read(path)?;
        let sha = super::sha256_hex(&bytes);
        let check_env = BTreeMap::from([
            ("PA_GUEST_TARBALL".to_string(), guest_path.clone()),
            ("PA_TARBALL_SHA256".to_string(), sha.clone()),
        ]);
        let check = self
            .exec_ready(
                sandbox_id,
                version::TARBALL_CHECK_SCRIPT,
                &check_env,
                None,
                deadline,
            )
            .await;
        if matches!(&check, Ok(output) if output.exit_code == 0) {
            return Ok(());
        }
        if self
            .upload_tarball(sandbox_id, local, &bytes, deadline)
            .await
            .is_ok()
        {
            return Ok(());
        }
        // The exec-stream fallback COPIES the tarball only: the guest may
        // be an older, running bot whose archive this repairs — the
        // install itself (its daemon stop above all) is not this path's
        // to run.
        let env = BTreeMap::from([
            ("PA_GUEST_TARBALL".to_string(), guest_path),
            ("PA_TARBALL_BYTES".to_string(), bytes.len().to_string()),
            ("PA_TARBALL_SHA256".to_string(), sha),
        ]);
        let output = self
            .exec_ready(
                sandbox_id,
                version::TARBALL_RESTORE_SCRIPT,
                &env,
                Some(&bytes),
                deadline,
            )
            .await?;
        check_exit("restore the bot tarball in the guest", &output)
    }

    /// Upload the local tarball to the guest's durable tarball path. The
    /// directory is made first: the gateway writes files, not
    /// directories.
    async fn upload_tarball(
        &self,
        sandbox_id: &str,
        local: &str,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<()> {
        let dir_env = BTreeMap::from([(
            "PA_TARBALL_DIR".to_string(),
            version::GUEST_TARBALL_DIR.to_string(),
        )]);
        let output = self
            .exec_ready(
                sandbox_id,
                version::TARBALL_DIR_SCRIPT,
                &dir_env,
                None,
                deadline,
            )
            .await?;
        check_exit("make the guest tarball directory", &output)?;
        let guest_path = version::guest_tarball_path(local);
        self.platform
            .upload(sandbox_id, &guest_path, bytes)
            .await
            .map_err(anyhow::Error::new)
    }

    /// The relay self-pause settings, off the runtime thread.
    async fn relay_settings(&self) -> SelfPauseSettings {
        let agent_dir = self.agent_dir.clone();
        tokio::task::spawn_blocking(move || SelfPauseSettings::read(&agent_dir))
            .await
            .unwrap_or_else(|error| {
                eprintln!("pa-daemon: bots: the relay settings read failed: {error}");
                SelfPauseSettings::default()
            })
    }

    /// Introduce `record`'s pause token to the relay, with the sandbox id
    /// the guest will name. Best effort: a failure is retried at the next
    /// wake and never blocks the spawn.
    async fn register_pause_token(&self, settings: &SelfPauseSettings, record: &BotRecord) {
        let (Some(endpoint), Some(token), Some(sandbox_id), Some(client)) = (
            settings.register_endpoint(&record.bot_id),
            record.pause_token.as_deref(),
            record.sandbox_id.as_deref(),
            self.relay_client.as_ref(),
        ) else {
            return;
        };
        let body = match serde_json::to_vec(&json!({
            "sandboxId": sandbox_id,
            "pauseToken": token,
        })) {
            Ok(body) => body,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bots: {}: the relay registration body failed: {error}",
                    record.name
                );
                return;
            }
        };
        let mut request = client
            .put(&endpoint)
            .header("Content-Type", "application/json")
            .body(body);
        if let Some(owner) = settings.token.as_deref() {
            request = request.header("Authorization", format!("Bearer {owner}"));
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => eprintln!(
                "pa-daemon: bots: {}: the relay registration answered {}; retrying at the next wake",
                record.name,
                response.status()
            ),
            Err(error) => eprintln!(
                "pa-daemon: bots: {}: the relay registration failed: {error}; retrying at the next wake",
                record.name
            ),
        }
    }

    /// Drop `bot_id`'s relay registration and wake-up schedules. Best
    /// effort: a missing relay or a failed call never blocks the local
    /// delete, and the relay also drops schedules when a wake answers 404.
    async fn delete_relay_bot(&self, bot_id: &str) {
        let settings = self.relay_settings().await;
        let (Some(endpoint), Some(client)) =
            (settings.delete_endpoint(bot_id), self.relay_client.as_ref())
        else {
            return;
        };
        let mut request = client.delete(&endpoint);
        if let Some(token) = settings.token.as_deref() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        match request.send().await {
            Ok(response)
                if response.status().is_success()
                    || response.status() == reqwest::StatusCode::NOT_FOUND => {}
            Ok(response) => eprintln!(
                "pa-daemon: bots: {bot_id}: the relay delete answered {}",
                response.status()
            ),
            Err(error) => {
                eprintln!("pa-daemon: bots: {bot_id}: the relay delete failed: {error}");
            }
        }
    }

    /// The header rules and guest auth for a new sandbox of `record`: its
    /// API keys, its GitHub access, and the owner's logins. Also returns
    /// the logins and the relay host the rules carry. Inside a bot that
    /// spawns bots, the children instead inherit this sandbox's rules and
    /// guest auth, and no platform secret is provisioned from inside a bot.
    async fn guest_credentials(
        &self,
        record: &BotRecord,
        github: bool,
    ) -> Result<(GuestCredentials, Vec<String>, Option<String>)> {
        self.credentials_for(record, Some(guest_provider(record)), github)
            .await
    }

    /// The header rules and guest auth for a bot that needs `provider`'s
    /// key or login (`None`: whatever the plan gives, with no required
    /// one). Returns the rules, the logins they carry, and the relay
    /// host they carry (`None`: no relay rule).
    async fn credentials_for(
        &self,
        record: &BotRecord,
        provider: Option<&str>,
        github: bool,
    ) -> Result<(GuestCredentials, Vec<String>, Option<String>)> {
        let mut logins = self.logins.prepare(provider.unwrap_or_default()).await?;
        let key_provider =
            provider.filter(|provider| !logins.providers.iter().any(|login| login == provider));
        let prime = self.bots_prime().await?;
        let relay = self.relay_settings().await;
        let relay_rule_sized = relay.rule_host().is_some() && record.pause_token.is_some();
        let mut credentials = retry(|| {
            self.platform.credentials(
                key_provider,
                github,
                logins.rules.len()
                    + usize::from(relay_rule_sized)
                    + usize::from(prime.bots_key.is_some()),
            )
        })
        .await?;
        credentials.network_rules.extend(logins.rules);
        // The sandbox API rule goes in before the MCP hosts are
        // fitted, so it counts against the platform's host limit; a
        // rule the user configured on that host keeps its headers.
        // The secret the rule references is ensured here, so every
        // bot that gets the rule can fill it.
        if let Some(key) = &prime.bots_key {
            self.platform
                .put_secret(
                    &super::credentials::bots_scoped_secret_name(key),
                    key,
                    "Prime Agent bot scoped sandbox credential",
                )
                .await?;
            let rules = std::mem::take(&mut credentials.network_rules);
            credentials.network_rules = super::credentials::with_bots_rule(rules, key);
            credentials.prime_config_json = Some(super::credentials::guest_prime_config(
                prime.cli_config.as_ref(),
                prime.team.as_ref(),
            ));
        }
        let mut relay_rule_host = None;
        // The relay pause rule: the relay's host only, carrying the bot's
        // per-bot token, whose platform secret was written once at the
        // mint. The Prime API key never gets a rule; the relay holds it,
        // not the bot.
        if let (Some(host), Some(_)) = (relay.rule_host(), record.pause_token.as_deref()) {
            // Another rule on the relay's host would win the pause
            // request's Authorization header, so the guest's pause
            // would authenticate as that rule's secret and fail.
            // Refuse the misconfiguration instead of arming a bot
            // whose self-pause cannot work.
            if credentials.network_rules.contains_key(&host) {
                bail!(
                    "the relay host {host} already carries another bot rule \
                     (a key, a login, or a custom secret); give the relay its own host"
                );
            }
            let name = pause_secret_name(&record.bot_id);
            credentials.network_rules.insert(
                host.clone(),
                pa_sandbox::HeaderRule {
                    headers: BTreeMap::from([(
                        "Authorization".to_string(),
                        format!("Bearer ${{prime.secrets.{name}}}"),
                    )]),
                },
            );
            relay_rule_host = Some(host);
        }
        let mut providers = logins.providers;
        let mut guest = logins.guest;
        // MCP hosts come last; past the platform's host limit they stay
        // home. The fit is decided BEFORE the refresh: an MCP login that
        // does not fit is never refreshed, so its token is never
        // uploaded for a sandbox that cannot use it.
        let mut taken: std::collections::BTreeSet<String> =
            credentials.network_rules.keys().cloned().collect();
        let mut left_out = Vec::new();
        let mut injections = Vec::new();
        for injection in std::mem::take(&mut logins.mcp) {
            let fits = taken.len() + injection.rules.len() <= super::secrets::MAX_RULE_HOSTS
                && injection.rules.keys().all(|host| !taken.contains(host));
            if fits {
                taken.extend(injection.rules.keys().cloned());
                injections.push(injection);
            } else {
                left_out.push(injection.provider);
            }
        }
        // A candidate whose refresh fails or moves endpoints frees its
        // host slot for the next one, in the same pass: the fit never
        // stays wasted on a login the sandbox cannot use.
        let mut remaining = std::mem::take(&mut logins.mcp_candidates);
        while !remaining.is_empty() {
            let mut picked = Vec::new();
            let mut rest = Vec::new();
            for candidate in remaining {
                if taken.len() < super::secrets::MAX_RULE_HOSTS && !taken.contains(&candidate.host)
                {
                    taken.insert(candidate.host.clone());
                    picked.push(candidate);
                } else {
                    rest.push(candidate);
                }
            }
            if picked.is_empty() {
                left_out.extend(rest.iter().map(|candidate| candidate.provider.clone()));
                break;
            }
            remaining = rest;
            let (mut injected, mcp_servers, mcp_connections, not_injected) =
                self.logins.prepare_mcp(&picked).await?;
            injections.append(&mut injected);
            logins.mcp_servers.extend(mcp_servers);
            logins.mcp_connections.extend(mcp_connections);
            for candidate in not_injected {
                // The skip's reason was already reported where it
                // happened (an endpoint move, a failed refresh, an
                // expired login): only free the slot here, so the
                // host-limit summary below names the logins the cap
                // alone kept out.
                taken.remove(&candidate.host);
            }
        }
        if !left_out.is_empty() {
            eprintln!(
                "bot credentials: past the platform's limit of {} rule hosts (or on a host \
                 already in use); these MCP logins are not injected: {}",
                super::secrets::MAX_RULE_HOSTS,
                left_out.join(", ")
            );
        }
        for injection in injections {
            credentials.network_rules.extend(injection.rules);
            guest.insert(injection.provider.clone(), injection.guest);
            providers.push(injection.provider);
        }
        let injected = |entries: BTreeMap<String, Value>| -> Option<Value> {
            let entries: serde_json::Map<String, Value> = entries
                .into_iter()
                .filter(|(server, _)| {
                    providers
                        .iter()
                        .any(|login| login.strip_prefix(super::logins::MCP_PREFIX) == Some(server))
                })
                .collect();
            (!entries.is_empty()).then_some(Value::Object(entries))
        };
        credentials.mcp_servers = injected(logins.mcp_servers);
        credentials.mcp_connections = injected(logins.mcp_connections);
        if !guest.is_empty() {
            let mut auth = match credentials.auth_json.take() {
                Some(Value::Object(auth)) => auth,
                _ => serde_json::Map::new(),
            };
            for (provider, record) in guest {
                auth.insert(provider, serde_json::to_value(record)?);
            }
            credentials.auth_json = Some(Value::Object(auth));
        }
        if record.bots {
            credentials.auth_json = Some(super::credentials::ensure_prime_inference(
                credentials.auth_json,
                prime.team.as_ref(),
            ));
        }
        Ok((credentials, providers, relay_rule_host))
    }

    async fn bots_prime(&self) -> Result<OwnerPrime> {
        let injects = self.injects(super::credentials::BOTS_PRIME_AUTH_ID).await;
        let agent_dir = self.agent_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut auth = pa_core::auth::AuthStorage::create(&agent_dir);
            let team = super::credentials::effective_prime_team_of(&mut auth);
            let cli_config = super::credentials::read_prime_cli_config_document(
                &pa_core::auth::default_prime_cli_config_path(),
            );
            let bots_key = injects
                .then(|| super::credentials::scoped_bots_prime_key(&mut auth))
                .transpose()?
                .flatten();
            Ok(OwnerPrime {
                bots_key,
                team,
                cli_config,
            })
        })
        .await
        .context("the Prime credential read failed")?
    }

    /// Run a guest command once the sandbox gateway answers: retries
    /// transport errors, and stops when the sandbox ends.
    pub(super) async fn exec_ready(
        &self,
        sandbox_id: &str,
        script: &str,
        env: &BTreeMap<String, String>,
        stdin: Option<&[u8]>,
        deadline: Instant,
    ) -> Result<ExecOutput> {
        let started = Instant::now();
        let mut attempt = 0_u32;
        let mut run = ExecRun::default();
        loop {
            match self
                .platform
                .exec(sandbox_id, &mut run, script, env, stdin)
                .await
            {
                Ok(output) => return Ok(output),
                Err(
                    PlatformError::Transient(reason)
                    | PlatformError::ServiceUnavailable(reason)
                    | PlatformError::Conflict(reason),
                ) => {
                    attempt += 1;
                    if attempt.is_multiple_of(4) {
                        let current = retry(|| self.platform.get(sandbox_id)).await?;
                        if current.status.is_terminal() {
                            bail!("bot sandbox {sandbox_id} ended before the guest answered: {reason}");
                        }
                    }
                    if Instant::now() >= deadline {
                        bail!("the bot guest did not answer in time: {reason}");
                    }
                }
                Err(error) => return Err(error.into()),
            }
            sleep_poll(started, deadline).await?;
        }
    }

    /// Record `checkpoint` as the newest one. The older ones stay until a
    /// newer checkpoint is durable ([`Self::prune_checkpoints`]).
    async fn replace_checkpoint(&self, record: &mut BotRecord, checkpoint: String) -> Result<()> {
        if record.checkpoint_id.as_ref() == Some(&checkpoint) {
            return Ok(());
        }
        if let Some(old) = record.checkpoint_id.replace(checkpoint) {
            record.older_checkpoint_ids.push(old);
        }
        *record = self.commit(record)?;
        self.prune_checkpoints(record).await
    }

    /// Delete the recorded checkpoints older than `restored`, the one the
    /// bot now runs from. Anything newer stays: it may still be uploading
    /// or may have refused to restore. A restored candidate the record
    /// knows keeps the position-based prune (the recorded list is
    /// chronological); one only the platform listed (an outside pause's,
    /// never recorded) prunes by creation time instead, because the
    /// record's own order says nothing about where it sits. A candidate
    /// of unknown age prunes nothing.
    async fn prune_before(
        &self,
        record: &mut BotRecord,
        restored: &RestoreCandidate,
        millis: &HashMap<String, u64>,
    ) -> Result<()> {
        let order: Vec<String> = record
            .older_checkpoint_ids
            .iter()
            .chain(record.checkpoint_id.iter())
            .cloned()
            .collect();
        if let Some(index) = order.iter().position(|id| id == &restored.id) {
            let mut stale = self.unrecorded_before(record, &restored.id).await;
            stale.extend(record.older_checkpoint_ids.drain(..index));
            return self.prune(record, stale).await;
        }
        let Some(restored_millis) = restored.millis else {
            return Ok(());
        };
        // Only the head's older list is pruned, never the head itself:
        // the head is the recorded newest (or a pending head newer than
        // every durable checkpoint), and both outrank a platform-only
        // restore.
        let mut stale = self.unrecorded_before(record, &restored.id).await;
        stale.extend(
            record
                .older_checkpoint_ids
                .iter()
                .filter(|id| {
                    millis
                        .get(id.as_str())
                        .is_some_and(|found| *found < restored_millis)
                })
                .cloned()
                .collect::<Vec<String>>(),
        );
        if stale.is_empty() {
            return Ok(());
        }
        record.older_checkpoint_ids.retain(|id| !stale.contains(id));
        self.prune(record, stale).await
    }

    /// Delete every checkpoint older than the newest durable one.
    async fn prune_checkpoints(&self, record: &mut BotRecord) -> Result<()> {
        if !self.manages(record) {
            return Ok(());
        }
        let label = bot_label(&record.bot_id);
        let listed = match retry(|| self.platform.list_checkpoints(&label)).await {
            Ok(listed) => Some(listed),
            Err(error) => {
                eprintln!(
                    "pa-daemon: bot {}: checkpoint list failed ({error}); pruning the recorded ones",
                    record.bot_id
                );
                None
            }
        };
        if let Some(listed) = listed {
            if let Some(winner) = listed
                .iter()
                .filter(|checkpoint| checkpoint.durable)
                .max_by(|a, b| {
                    checkpoint_millis(a)
                        .cmp(&checkpoint_millis(b))
                        .then_with(|| a.id.cmp(&b.id))
                })
            {
                let winner_id = winner.id.clone();
                let winner_millis = checkpoint_millis(winner);
                let mut newest_listed: Option<&BotCheckpoint> = None;
                for checkpoint in &listed {
                    if newest_listed.is_none_or(|found| {
                        checkpoint_millis(checkpoint) >= checkpoint_millis(found)
                    }) {
                        newest_listed = Some(checkpoint);
                    }
                }
                let newest_listed_id = newest_listed.map(|checkpoint| checkpoint.id.as_str());
                let head_is_pending = record.checkpoint_id.as_deref().is_some_and(|head| {
                    head != winner_id
                        && listed
                            .iter()
                            .find(|checkpoint| checkpoint.id == head)
                            .is_some_and(|checkpoint| {
                                checkpoint.is_pending()
                                    && checkpoint_millis(checkpoint) >= winner_millis
                            })
                });
                let mut changed = false;
                let mut stale = Vec::new();
                if !head_is_pending {
                    if let Some(head) = record.checkpoint_id.as_deref() {
                        if head != winner_id {
                            if let Some(listed_head) =
                                listed.iter().find(|checkpoint| checkpoint.id == head)
                            {
                                if !listed_head.durable
                                    && (checkpoint_millis(listed_head) < winner_millis
                                        || (listed_head.failed
                                            && newest_listed_id != Some(listed_head.id.as_str())))
                                {
                                    record.checkpoint_id = Some(winner_id.clone());
                                    changed = true;
                                }
                            }
                        }
                    } else {
                        record.checkpoint_id = Some(winner_id.clone());
                        changed = true;
                    }
                }
                let mut kept_older = Vec::new();
                for id in record.older_checkpoint_ids.drain(..) {
                    if record.checkpoint_id.as_deref() == Some(id.as_str()) {
                        changed = true;
                        continue;
                    }
                    if id == winner_id {
                        kept_older.push(id);
                        continue;
                    }
                    match listed.iter().find(|checkpoint| checkpoint.id == id) {
                        Some(checkpoint)
                            if checkpoint.is_pending()
                                || (!checkpoint.failed
                                    && checkpoint_millis(checkpoint) >= winner_millis)
                                || (checkpoint.failed
                                    && newest_listed_id == Some(checkpoint.id.as_str())
                                    && checkpoint_millis(checkpoint) >= winner_millis) =>
                        {
                            kept_older.push(id);
                        }
                        Some(_) => {
                            stale.push(id);
                            changed = true;
                        }
                        None => {
                            changed = true;
                        }
                    }
                }
                if head_is_pending && !kept_older.contains(&winner_id) {
                    let insert_at = kept_older
                        .iter()
                        .position(|id| {
                            listed
                                .iter()
                                .find(|checkpoint| checkpoint.id == *id)
                                .is_some_and(|checkpoint| {
                                    checkpoint_millis(checkpoint) > winner_millis
                                })
                        })
                        .unwrap_or(kept_older.len());
                    kept_older.insert(insert_at, winner_id.clone());
                    changed = true;
                }
                record.older_checkpoint_ids = kept_older;
                for checkpoint in &listed {
                    let prune_external = if checkpoint.failed {
                        checkpoint_millis(checkpoint) < winner_millis
                            || newest_listed_id != Some(checkpoint.id.as_str())
                    } else {
                        checkpoint.durable
                            && checkpoint.id != winner_id
                            && checkpoint_millis(checkpoint) < winner_millis
                    };
                    if prune_external
                        && record.checkpoint_id.as_deref() != Some(checkpoint.id.as_str())
                        && !record.older_checkpoint_ids.contains(&checkpoint.id)
                        && !stale.contains(&checkpoint.id)
                    {
                        stale.push(checkpoint.id.clone());
                    }
                }
                if stale.is_empty() {
                    if changed {
                        *record = self.commit(record)?;
                    }
                    return Ok(());
                }
                return self.prune(record, stale).await;
            }
        }
        let mut oldest_first = record.older_checkpoint_ids.clone();
        oldest_first.extend(record.checkpoint_id.clone());
        let mut newest_durable = None;
        for (index, checkpoint) in oldest_first.iter().enumerate().rev() {
            if retry(|| self.platform.durable_checkpoint(checkpoint))
                .await?
                .is_some()
            {
                newest_durable = Some(index);
                break;
            }
        }
        let Some(index) = newest_durable else {
            return Ok(());
        };
        let mut stale = self.unrecorded_before(record, &oldest_first[index]).await;
        stale.extend(record.older_checkpoint_ids.drain(..index));
        self.prune(record, stale).await
    }

    /// The bot's durable checkpoints on the platform that are older than
    /// `kept` and not in the record: the ones an outside pause froze (a
    /// guest self-pause, or a pause the owner then resumed). Empty when the
    /// list fails or does not hold `kept` yet.
    async fn unrecorded_before(&self, record: &BotRecord, kept: &str) -> Vec<String> {
        let label = bot_label(&record.bot_id);
        let listed = match retry(|| self.platform.list_checkpoints(&label)).await {
            Ok(listed) => listed,
            Err(error) => {
                eprintln!(
                    "pa-daemon: bot {}: checkpoint list failed ({error}); pruning the recorded ones",
                    record.bot_id
                );
                return Vec::new();
            }
        };
        let Some(kept) = listed
            .iter()
            .find(|checkpoint| checkpoint.id == kept)
            .map(checkpoint_millis)
        else {
            return Vec::new();
        };
        listed
            .into_iter()
            .filter(|checkpoint| {
                checkpoint.durable
                    && checkpoint_millis(checkpoint) < kept
                    && record.checkpoint_id.as_ref() != Some(&checkpoint.id)
                    && !record.older_checkpoint_ids.contains(&checkpoint.id)
            })
            .map(|checkpoint| checkpoint.id)
            .collect()
    }

    /// Delete `stale` checkpoints, tracked as orphans until each delete
    /// succeeds.
    async fn prune(&self, record: &mut BotRecord, stale: Vec<String>) -> Result<()> {
        if stale.is_empty() {
            return Ok(());
        }
        lock(&self.registry).add_orphans(&stale)?;
        *record = self.commit(record)?;
        self.delete_orphans(stale).await
    }

    /// Delete tracked orphan checkpoints; a failed delete stays tracked.
    async fn delete_orphans(&self, checkpoints: Vec<String>) -> Result<()> {
        for checkpoint in checkpoints {
            match retry_transient(|| self.platform.delete_checkpoint(&checkpoint)).await {
                Ok(()) => lock(&self.registry).remove_orphan(&checkpoint)?,
                Err(error) => {
                    eprintln!("pa-daemon: could not delete bot checkpoint {checkpoint}: {error}");
                }
            }
        }
        Ok(())
    }

    async fn delete_locked(&self, bot_id: &str) -> Result<()> {
        // Stop future relay wakes before the sandboxes and checkpoints go.
        self.delete_relay_bot(bot_id).await;
        let record = self.get(bot_id);
        // The bot's pause-token platform secret goes with the bot, or every
        // deleted bot leaves a bearer-token secret on the owner's account
        // for good. Best effort, like the relay delete: a missing secret
        // is success, and a failure never blocks the local delete. The
        // name is the bot's alone, so the delete also runs while a relay
        // is configured without a recorded token: a mint whose record
        // never committed must not outlive its bot either.
        if record
            .as_ref()
            .is_some_and(|record| record.pause_token.is_some())
            || self.relay_settings().await.rule_host().is_some()
        {
            let name = pause_secret_name(bot_id);
            if let Err(error) = retry(|| self.platform.delete_secret(&name)).await {
                eprintln!(
                    "pa-daemon: bots: {bot_id}: the pause-token secret could not be deleted: {error}"
                );
            }
        }
        self.delete_sandboxes(bot_id, record.as_ref()).await?;
        let label = bot_label(bot_id);
        let mirror_parent = record
            .as_ref()
            .and_then(|record| self.mirror_parent(record));
        let Some(record) = record else {
            return Ok(());
        };
        let mut checkpoints = record.older_checkpoint_ids;
        checkpoints.extend(record.checkpoint_id);
        if mirror_parent.is_some() {
            let owned: BTreeSet<String> = retry(|| self.platform.list_checkpoints(&label))
                .await?
                .into_iter()
                .map(|checkpoint| checkpoint.id)
                .collect();
            checkpoints.retain(|id| owned.contains(id));
        } else {
            // Outside pauses freeze checkpoints the record never holds.
            match retry(|| self.platform.list_checkpoints(&label)).await {
                Ok(listed) => {
                    for checkpoint in listed {
                        if !checkpoints.contains(&checkpoint.id) {
                            checkpoints.push(checkpoint.id);
                        }
                    }
                }
                Err(error) => eprintln!(
                    "pa-daemon: bot {bot_id}: checkpoint list failed ({error}); deleting the recorded ones"
                ),
            }
        }
        {
            let mut registry = lock(&self.registry);
            registry.add_orphans(&checkpoints)?;
            registry.remove(bot_id)?;
        }
        let mut spawns = read_spawns_marker(&self.agent_dir);
        if spawns.remove(bot_id) {
            let _ = write_spawns_marker(&self.agent_dir, &spawns);
        }
        super::harness_sync::remove_base(&self.agent_dir, bot_id);
        super::harness_sync::remove_pending_queue(&self.agent_dir, bot_id);
        super::ledger::BotLedger::new(&self.agent_dir, bot_id).delete();
        self.delete_orphans(checkpoints).await
    }

    /// The parent bot of a mirrored child row: a bot's child this daemon
    /// never spawned, whose ids are claims its parent bot's guest made.
    fn mirror_parent(&self, record: &BotRecord) -> Option<String> {
        record
            .parent_bot_id
            .clone()
            .filter(|_| !self.manages(record))
    }

    /// Delete every live sandbox of `bot_id`; `record` is its registry
    /// record, when it has one.
    async fn delete_sandboxes(&self, bot_id: &str, record: Option<&BotRecord>) -> Result<()> {
        let label = bot_label(bot_id);
        // A mirrored child row (a bot's child this daemon never spawned)
        // carries ids its parent bot's guest reported, so they are claims,
        // not facts. Only what the platform's labels confirm is deleted:
        // the parent label must name the sandbox, this child's label must
        // name it with it, and the child label's checkpoint list must own
        // each checkpoint. A forged row therefore cannot delete another
        // bot's sandbox or checkpoint, and the cached ids are never
        // deleted as-is.
        let mirror_parent = record.and_then(|record| self.mirror_parent(record));
        let mut sandbox_ids: Vec<String> = match mirror_parent.as_deref() {
            Some(parent) => {
                let scoped = super::parent_label(parent);
                retry(|| self.platform.list(&scoped))
                    .await?
                    .into_iter()
                    .filter(|sandbox| {
                        sandbox.status != BotStatus::Stopped && sandbox.labels.contains(&label)
                    })
                    .map(|sandbox| sandbox.id)
                    .collect()
            }
            // An errored sandbox still exists on the account, so it is
            // deleted too.
            None => retry(|| self.platform.list(&label))
                .await?
                .into_iter()
                .filter(|sandbox| sandbox.status != BotStatus::Stopped)
                .map(|sandbox| sandbox.id)
                .collect(),
        };
        if mirror_parent.is_none() {
            if let Some(cached) = record.and_then(|record| record.sandbox_id.clone()) {
                if !sandbox_ids.contains(&cached) {
                    sandbox_ids.push(cached);
                }
            }
        }
        for sandbox_id in &sandbox_ids {
            retry(|| self.platform.delete(sandbox_id)).await?;
        }
        Ok(())
    }
}

/// The bot ids that may spawn bots, durably recorded next to the registry:
/// the platform labels are set at create only, so `allow_spawns` marks a
/// running bot here, where a registry rebuild still finds the flag.
fn spawns_marker_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("bots").join("spawns.json")
}

pub(super) fn read_spawns_marker(agent_dir: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(spawns_marker_path(agent_dir))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_spawns_marker(agent_dir: &Path, ids: &BTreeSet<String>) -> Result<()> {
    let path = spawns_marker_path(agent_dir);
    if let Some(dir) = path.parent() {
        pa_core::platform::perms::create_dir_all_private(dir)?;
    }
    crate::descriptor::write_file_atomic(&path, &serde_json::to_string(ids)?)
}

fn is_transient(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<PlatformError>(),
        Some(
            PlatformError::Transient(_)
                | PlatformError::ServiceUnavailable(_)
                | PlatformError::Conflict(_)
        )
    )
}

/// True when a create's conflict refusal says the checkpoint restores only
/// with its memory: the platform's 409 detail names `restore_memory`, so a
/// disk-only create of that checkpoint can never succeed.
fn refuses_disk_restore(error: &PlatformError) -> bool {
    matches!(error, PlatformError::Conflict(reason) if reason.contains("restore_memory"))
}

/// sha256 of `bot_id:generation:source`, first 32 hex chars (orbs
/// `_deterministic_idempotency_key`): a retried create returns the same sandbox.
#[must_use]
pub fn idempotency_key(bot_id: &str, generation: u32, source: &str) -> String {
    sha256_hex(format!("{bot_id}:{generation}:{source}").as_bytes())[..32].to_string()
}

/// The guest session's model and thinking, as the record's fields: the
/// `get_state` summary's model (its provider and id, joined like a spawn
/// selector) and its effective thinking level. `None` when the summary
/// carries no model; a `"default"` (unset) level keeps the record's
/// thinking.
fn guest_model_choice(state: &Value) -> Option<(Option<String>, Option<String>)> {
    let model = state.get("model").and_then(|model| {
        let id = model.get("id").and_then(Value::as_str)?;
        Some(match model.get("provider").and_then(Value::as_str) {
            Some(provider) => format!("{provider}/{id}"),
            None => id.to_string(),
        })
    })?;
    let thinking = state
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .filter(|level| *level != "default")
        .map(str::to_string);
    Some((Some(model), thinking))
}

/// The provider the guest's model belongs to.
fn guest_provider(record: &BotRecord) -> &str {
    record
        .model
        .as_deref()
        .and_then(|model| model.split_once('/'))
        .map_or(PRIME_INFERENCE_PROVIDER_ID, |(provider, _)| provider)
}

/// The auth storage entry that holds the relay's registration token
/// (`prime-agent bots relay set`).
pub const RELAY_TOKEN_AUTH_ID: &str = "prime-agent-bots-relay";

/// Store the relay's registration token, or remove it with `None`. True
/// when a token was stored before. Blocking.
///
/// # Errors
/// Returns an error when the auth storage cannot be read or written.
pub fn store_relay_token(agent_dir: &Path, token: Option<&str>) -> Result<bool> {
    let mut auth = AuthStorage::create(agent_dir);
    if let Some(error) = auth.load_error() {
        bail!("the auth storage could not be read: {error}");
    }
    let stored = auth.has(RELAY_TOKEN_AUTH_ID);
    match token {
        Some(token) => auth.set(
            RELAY_TOKEN_AUTH_ID,
            AuthCredential::ApiKey {
                key: token.to_string(),
                prime_team: None,
            },
        ),
        None => auth.remove(RELAY_TOKEN_AUTH_ID),
    }
    if let Some(error) = auth.drain_errors().into_iter().next() {
        bail!("the relay token was not saved: {error}");
    }
    Ok(stored)
}

/// The relay self-pause settings: `bots.relay.url` (the relay; unset
/// turns the guest-side self-pause off), the registration token from the
/// auth storage ([`RELAY_TOKEN_AUTH_ID`]), and `bots.selfPauseMinutes`
/// (the idle window; `0` disables it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SelfPauseSettings {
    pub url: String,
    pub token: Option<String>,
    pub minutes: u64,
}

impl SelfPauseSettings {
    /// Read from the global settings and the auth storage of `agent_dir`.
    fn read(agent_dir: &Path) -> Self {
        let settings = pa_core::settings::SettingsManager::create(agent_dir, agent_dir);
        let token = match AuthStorage::create(agent_dir)
            .get_all()
            .credential(RELAY_TOKEN_AUTH_ID)
        {
            Some(AuthCredential::ApiKey { key, .. }) if !key.is_empty() => Some(key),
            _ => None,
        };
        Self {
            url: settings.get_bots_relay_url().unwrap_or_default(),
            token,
            minutes: settings
                .get_bots_self_pause_minutes()
                .unwrap_or(super::self_pause::DEFAULT_IDLE_MINUTES),
        }
    }

    /// The relay's rule host: the exact DNS host of its URL, the tightest
    /// scope a header rule allows.
    fn rule_host(&self) -> Option<String> {
        super::credentials::base_url_host(&self.url)
    }

    /// The pause endpoint of one bot: the only relay path the guest
    /// calls. The bot id is a URL path segment, encoded as one: a
    /// forged id never escapes the `/api/bots/` prefix.
    fn pause_endpoint(&self, bot_id: &str) -> Option<String> {
        bot_endpoint(&self.url, bot_id).map(|endpoint| format!("{endpoint}/pause"))
    }

    /// The registration endpoint of one bot: where the daemon introduces
    /// its pause token.
    fn register_endpoint(&self, bot_id: &str) -> Option<String> {
        bot_endpoint(&self.url, bot_id)
    }

    /// The delete endpoint of one bot: where the daemon drops its relay
    /// registration and wake-up schedules.
    fn delete_endpoint(&self, bot_id: &str) -> Option<String> {
        self.register_endpoint(bot_id)
    }
}

/// The platform secret holding `bot`'s relay pause token: one per bot,
/// stable across wakes (a rotation updates the value).
fn pause_secret_name(bot_id: &str) -> String {
    format!(
        "PRIME_AGENT_BOT_PAUSE_{}",
        super::credentials::key_fingerprint(bot_id)
    )
}

/// The owner's Prime credential pieces a bot's guest carries.
struct OwnerPrime {
    /// The scoped prime-bots API key: provisioned as a platform
    /// secret and injected by the sandbox API header rule, never
    /// written inside a sandbox. `None` when the owner holds no
    /// dedicated bots key.
    bots_key: Option<String>,
    /// The team the key bills to.
    team: Option<pa_core::auth::PrimeTeamCredential>,
    /// The prime CLI's config document (`~/.prime/config.json`), whose
    /// non-secret fields the guest's config preserves.
    cli_config: Option<Value>,
}

fn bootstrap_env(record: &BotRecord, self_pause: &SelfPauseSettings) -> BTreeMap<String, String> {
    // The model and thinking seed a NEW session only: the guest client
    // drops them when it reopens an existing session file, because that
    // session pins its own (every guest `set_model` lands there).
    let mut config = json!({ "cwd": "/root" });
    if let Some(model) = &record.model {
        match model.split_once('/') {
            Some((provider, id)) => {
                config["provider"] = json!(provider);
                config["model"] = json!(id);
            }
            None => config["model"] = json!(model),
        }
    }
    if let Some(thinking) = &record.thinking {
        config["thinking"] = json!(thinking);
    }
    let mut env = BTreeMap::from([
        (
            "PRIME_AGENT_DAEMON_SOCKET".to_string(),
            super::GUEST_DAEMON_SOCKET.to_string(),
        ),
        ("BOT_CLIENT".to_string(), BOT_CLIENT.to_string()),
        ("BOT_SETTINGS_PY".to_string(), GUEST_SETTINGS_PY.to_string()),
        ("BOT_NAME".to_string(), record.name.clone()),
        (
            super::remote_parent::REMOTE_PARENT_ENV.to_string(),
            super::remote_parent::REMOTE_PARENT_NAME.to_string(),
        ),
        ("BOT_CONFIG".to_string(), config.to_string()),
        (
            "NODE_EXTRA_CA_CERTS".to_string(),
            super::credentials::PLATFORM_CA_PATH.to_string(),
        ),
        (
            "PLATFORM_CA".to_string(),
            super::credentials::PLATFORM_CA_PATH.to_string(),
        ),
    ]);
    if let Some(file) = &record.guest_session_file {
        env.insert("BOT_SESSION_FILE".to_string(), file.clone());
    }
    // The guest daemon's idle self-pause: the file the bootstrap writes
    // from these arms it, and every wake rewrites the file.
    if let Some(sandbox_id) = &record.sandbox_id {
        env.insert("PRIME_AGENT_BOT_ID".to_string(), record.bot_id.clone());
        env.insert("PRIME_AGENT_BOT_SANDBOX_ID".to_string(), sandbox_id.clone());
        env.insert(
            super::self_pause::SELF_PAUSE_ENV.to_string(),
            super::GUEST_SELF_PAUSE_FILE.to_string(),
        );
        env.insert("BOT_RELAY_URL".to_string(), self_pause.url.clone());
        env.insert(
            "BOT_SELF_PAUSE_URL".to_string(),
            self_pause
                .pause_endpoint(&record.bot_id)
                .unwrap_or_default(),
        );
        env.insert(
            "BOT_SELF_PAUSE_MINUTES".to_string(),
            self_pause.minutes.to_string(),
        );
    }
    super::github::guest_env(record.github, record.git_identity.as_ref(), &mut env);
    env
}

pub(super) fn check_exit(action: &str, output: &ExecOutput) -> Result<()> {
    if output.exit_code == 0 {
        return Ok(());
    }
    let detail = if output.stderr.trim().is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    bail!(
        "{action} failed (exit {}): {}",
        output.exit_code,
        super::scrub_controls(detail.trim())
    )
}

/// Copy the fields a lifecycle step owns from its working copy.
fn copy_lifecycle(from: &BotRecord, to: &mut BotRecord) {
    to.sandbox_id.clone_from(&from.sandbox_id);
    to.status = from.status;
    to.checkpoint_id.clone_from(&from.checkpoint_id);
    to.older_checkpoint_ids
        .clone_from(&from.older_checkpoint_ids);
    to.version.clone_from(&from.version);
    to.guest_session_id.clone_from(&from.guest_session_id);
    to.guest_session_file.clone_from(&from.guest_session_file);
    to.generation = from.generation;
    to.git_identity.clone_from(&from.git_identity);
    to.logins.clone_from(&from.logins);
    to.pause_token.clone_from(&from.pause_token);
    to.pause_rule_host.clone_from(&from.pause_rule_host);
    to.prime_rule = from.prime_rule;
    to.bots = from.bots;
    to.pending_guest.clone_from(&from.pending_guest);
}

/// The sandbox is gone: the next create must use a new idempotency key,
/// and the next sandbox's version is unknown until it is probed.
fn lose_sandbox(record: &mut BotRecord) {
    // Nothing to lose when an abandon path already lost it: bumping the
    // generation again would desync the record from the idempotency key
    // a pre-crash create already used, so its replay would mint a second
    // sandbox instead.
    if record.sandbox_id.is_none() {
        return;
    }
    record.sandbox_id = None;
    record.version.clear();
    record.status = BotStatus::Stopped;
    record.generation += 1;
}

fn label_value(labels: &[String], prefix: &str) -> Option<String> {
    labels
        .iter()
        .find_map(|label| label.strip_prefix(prefix).filter(|value| !value.is_empty()))
        .map(str::to_string)
}

/// The relay's per-bot endpoint `<base>/api/bots/<bot_id>`, with the bot id
/// pushed as one encoded URL path segment: a forged id never escapes the
/// `/api/bots/` prefix or rewrites the path. `None` when no relay URL is
/// set or the URL cannot host path segments.
fn bot_endpoint(base: &str, bot_id: &str) -> Option<String> {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let mut url = url::Url::parse(base).ok()?;
    url.path_segments_mut()
        .ok()?
        .push("api")
        .push("bots")
        .push(bot_id);
    Some(url.to_string())
}

fn sort_newest_first(sandboxes: &mut [BotSandbox]) {
    sandboxes.sort_by(|a, b| b.created_at.cmp(&a.created_at));
}

/// A checkpoint's creation time as epoch milliseconds; an unparseable
/// stamp counts as the oldest, so it never wins an ordering. A plain
/// string comparison misorders RFC 3339 precision variants
/// (`10:00:00Z` sorts after `10:00:00.500Z`).
fn checkpoint_millis(checkpoint: &BotCheckpoint) -> u64 {
    parse_iso_millis(&checkpoint.created_at).unwrap_or(0)
}

/// The most bytes a merged child row's string field may carry: the guest
/// writes them, so a hostile or torn row cannot stuff the registry with
/// megabyte strings.
const MAX_CHILD_FIELD_BYTES: usize = 256;

/// A guest row's string field, bounded: `None` past
/// [`MAX_CHILD_FIELD_BYTES`], so an oversized field drops the row instead
/// of bloating the registry.
fn bounded_text(row: &Value, key: &str) -> Option<String> {
    let text = row.get(key).and_then(Value::as_str)?;
    (text.len() <= MAX_CHILD_FIELD_BYTES).then(|| text.to_string())
}

/// One `list_bots` row of a bot's daemon, as this daemon's record for the
/// child: the row's facts over an existing record's, the fields the row
/// does not carry kept from it. `None` for a row without identity, an id
/// this daemon could never safely name a file or URL by, an oversized
/// field, or one whose bot never provisioned (no sandbox and no
/// checkpoint). The owner is the parent bot's recorded owner, never the
/// row's claim: a mirrored row belongs to the same owner as its parent.
fn child_record(
    row: &Value,
    parent_bot_id: &str,
    owner_session_id: &str,
    existing: Option<BotRecord>,
) -> Option<BotRecord> {
    let bot_id = bounded_text(row, "botId")?;
    if !super::is_valid_bot_id(&bot_id) {
        return None;
    }
    // Every string field the row carries is bounded: an oversized one
    // drops the whole row instead of bloating the registry.
    for key in [
        "name",
        "sandboxId",
        "checkpointId",
        "version",
        "model",
        "guestSessionId",
    ] {
        if row
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| text.len() > MAX_CHILD_FIELD_BYTES)
        {
            return None;
        }
    }
    if row.get("sandboxId").and_then(Value::as_str).is_none()
        && row.get("checkpointId").and_then(Value::as_str).is_none()
    {
        return None;
    }
    let existing = existing.unwrap_or_default();
    let field = |key: &str| row.get(key).cloned().unwrap_or(Value::Null);
    let status = serde_json::from_value(field("status")).unwrap_or(BotStatus::Stopped);
    // A bot runs this daemon's version, so its rows carry the status stamp
    // and the closed running time.
    let status_since = field("statusSince").as_i64()?;
    let running_ms = field("closedRunningMs").as_i64()?;
    let name = bounded_text(row, "name").unwrap_or_default();
    // A guest-reported name with control characters drops the whole row:
    // it never reaches the registry or an error format.
    if super::has_control_chars(&name) {
        return None;
    }
    Some(BotRecord {
        bot_id,
        name,
        owner_session_id: owner_session_id.to_string(),
        owner_active_session_id: None,
        sandbox_id: bounded_text(row, "sandboxId"),
        status,
        checkpoint_id: bounded_text(row, "checkpointId"),
        older_checkpoint_ids: existing.older_checkpoint_ids,
        version: bounded_text(row, "version").unwrap_or_default(),
        model: bounded_text(row, "model"),
        thinking: existing.thinking,
        created_at: field("createdAt").as_i64().unwrap_or_default(),
        last_turn_at: field("lastTurnAt").as_i64(),
        guest_session_id: bounded_text(row, "guestSessionId").unwrap_or_default(),
        guest_session_file: existing.guest_session_file,
        generation: existing.generation,
        github: row.get("github").and_then(Value::as_bool).unwrap_or(false),
        git_identity: existing.git_identity,
        logins: existing.logins,
        // Host-side fields the guest rows never carry: keep what the
        // registry already holds, so a sync does not drop the child's
        // relay authentication.
        pause_rule_host: existing.pause_rule_host,
        bots: false,
        parent_bot_id: Some(parent_bot_id.to_string()),
        brokered: false,
        pause_at: field("pauseAt").as_i64(),
        // The child's own follower verdict, as its daemon reported it.
        pause_held: row.get("pauseHeld").and_then(Value::as_bool) == Some(true),
        status_since: Some(status_since),
        // The record adds the open interval from `status_since` itself.
        running_ms,
        pause_token: existing.pause_token,
        prime_rule: existing.prime_rule,
        // The guest row carries the child's size; an older guest's row
        // keeps what the registry already holds.
        cpu: field("cpu")
            .as_u64()
            .and_then(|cpu| u32::try_from(cpu).ok())
            .or(existing.cpu),
        memory_gb: field("memoryGb")
            .as_u64()
            .and_then(|memory_gb| u32::try_from(memory_gb).ok())
            .or(existing.memory_gb),
        pending_guest: None,
    })
}

/// A registry record rebuilt from a live sandbox's labels. `None` for an
/// id this daemon could never safely name a file or URL by.
pub(super) fn rebuilt_record(bot_id: &str, sandbox: &BotSandbox) -> Option<BotRecord> {
    if !super::is_valid_bot_id(bot_id) {
        return None;
    }
    let now = now_ms();
    Some(BotRecord {
        bot_id: bot_id.to_string(),
        // A platform-supplied name is guest-adjacent: it never reaches a
        // log or an error format with control characters.
        name: super::scrub_name(&sandbox.name),
        owner_session_id: label_value(&sandbox.labels, &format!("{BOT_LABEL}-owner:"))
            .unwrap_or_default(),
        owner_active_session_id: None,
        sandbox_id: Some(sandbox.id.clone()),
        status: sandbox.status,
        checkpoint_id: None,
        older_checkpoint_ids: Vec::new(),
        version: String::new(),
        model: None,
        thinking: None,
        created_at: now,
        last_turn_at: None,
        guest_session_id: String::new(),
        guest_session_file: None,
        // The lost record's generation is unknown; a time-based one is past
        // every generation the bot used, so no old idempotency key repeats.
        generation: u32::try_from(now_ms() / 1000).unwrap_or(u32::MAX),
        github: sandbox.labels.iter().any(|label| label == GITHUB_LABEL),
        bots: sandbox
            .labels
            .iter()
            .any(|label| label == super::BOTS_LABEL),
        // The guest's git config already holds it.
        git_identity: None,
        logins: sandbox
            .labels
            .iter()
            .filter_map(|label| label.strip_prefix(LOGIN_LABEL_PREFIX))
            .map(str::to_string)
            .collect(),
        // A rebuilt record gets a fresh one at its next wake.
        pause_token: None,
        pause_rule_host: None,
        // The lost record's marker is unknown; the next wake pushes the
        // fresh rules once, then the marker holds again.
        prime_rule: false,
        parent_bot_id: label_value(&sandbox.labels, &format!("{BOT_LABEL}-parent:")),
        brokered: false,
        pause_at: None,
        pause_held: false,
        status_since: Some(now),
        running_ms: 0,
        // The size labels a sized create wrote survive the lost registry.
        cpu: label_value(&sandbox.labels, super::CPU_LABEL_PREFIX).and_then(|cpu| cpu.parse().ok()),
        memory_gb: label_value(&sandbox.labels, super::MEMORY_LABEL_PREFIX)
            .and_then(|memory_gb| memory_gb.parse().ok()),
        pending_guest: None,
    })
}

/// Whether `owner` names a session this agent dir can prove: the nested
/// context's owner (inside a bot, trusted without a provable session), or
/// a session of this agent dir. The proof set in `owned_sessions` is built
/// on first use and reused: the session walk and the spawn ledger cost
/// real work, so they run only when the platform listing shows a bot this
/// registry never had.
async fn owned_session(
    owner: &str,
    agent_dir: &Path,
    owned_sessions: &mut Option<BTreeSet<String>>,
) -> Result<bool> {
    if owned_sessions.is_none() {
        let agent_dir = agent_dir.to_path_buf();
        let sessions = tokio::task::spawn_blocking(move || agent_dir_sessions(&agent_dir))
            .await
            .context("read this agent dir's sessions")?;
        *owned_sessions = Some(sessions);
    }
    Ok(owned_sessions
        .as_ref()
        .is_some_and(|sessions| sessions.contains(owner)))
}

/// The durable session ids this agent dir can prove: every saved session
/// file (live and archived) plus every live RLM child edge in the spawn
/// ledger, by the durable id of the edge's session file. A bot whose owner
/// label names none of these belongs to another agent dir on the same team
/// account.
fn agent_dir_sessions(agent_dir: &Path) -> BTreeSet<String> {
    let mut sessions = BTreeSet::new();
    let Ok(sessions_dir) = crate::paths::sessions_dir(agent_dir) else {
        return sessions;
    };
    let archive = agent_dir.join("sessions-archive");
    for dir in [sessions_dir.as_path(), archive.as_path()] {
        sessions.extend(
            crate::session_store::list_sessions(dir)
                .into_iter()
                .map(|info| info.id),
        );
    }
    let ledger = crate::rlm_ledger::RlmSpawnLedger::new(agent_dir, &sessions_dir, |_| {});
    match ledger.edges(false) {
        // The durable session id from the edge's session file, never the
        // rlm child id (`sub-…`): the owner label holds the durable id a
        // child worker seeds from its own session file, so an edge that
        // contributed its child id could never prove an owner.
        Ok(edges) => sessions.extend(edges.into_iter().filter_map(|edge| {
            crate::session_store::read_session_info(Path::new(&edge.child)).map(|info| info.id)
        })),
        Err(error) => eprintln!(
            "pa-daemon: bots: spawn ledger unreadable, no ledger child proves a bot owner: {error:#}"
        ),
    }
    sessions
}

/// Retry 409, 5xx, and network failures with backoff (orbs `_request_resume_with_retry`).
async fn retry_transient<T, F, Fut>(mut call: F) -> PlatformResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = PlatformResult<T>>,
{
    let mut delay = Duration::from_millis(250);
    let mut attempt = 1;
    loop {
        match call().await {
            Err(PlatformError::Transient(_) | PlatformError::ServiceUnavailable(_))
                if attempt < RETRY_ATTEMPTS =>
            {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
                attempt += 1;
            }
            result => return result,
        }
    }
}

pub(super) async fn retry<T, F, Fut>(mut call: F) -> PlatformResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = PlatformResult<T>>,
{
    let mut delay = Duration::from_millis(250);
    let mut attempt = 1;
    loop {
        match call().await {
            Err(
                PlatformError::Conflict(_)
                | PlatformError::Transient(_)
                | PlatformError::ServiceUnavailable(_),
            ) if attempt < RETRY_ATTEMPTS => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// Retry a create's transient failures like [`retry`], but surface a
/// restore-memory refusal at once: it is permanent, so the retry budget
/// must not burn on it and the caller can restore with the memory
/// instead.
async fn retry_create<T, F, Fut>(mut call: F) -> PlatformResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = PlatformResult<T>>,
{
    let mut delay = Duration::from_millis(250);
    let mut attempt = 1;
    loop {
        match call().await {
            Err(error) if refuses_disk_restore(&error) => return Err(error),
            Err(
                PlatformError::Conflict(_)
                | PlatformError::Transient(_)
                | PlatformError::ServiceUnavailable(_),
            ) if attempt < RETRY_ATTEMPTS => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// What polling a sandbox for `Running` found. The deadline expiring is
/// its own outcome — not an error — so a restore stuck past its cap can
/// be told apart from a platform fault and get the delete-and-fall-back
/// path.
enum PollOutcome {
    Running(BotSandbox),
    Ended,
    TimedOut,
}

/// One checkpoint a restore can try: its id, and its creation time in
/// epoch milliseconds when the platform's listing reported it. `None`
/// marks a recorded id the listing no longer returns — probably already
/// deleted — which is never pruned against, since its age is unknown.
struct RestoreCandidate {
    id: String,
    millis: Option<u64>,
}

/// Add `id` to `candidates` unless it is already there.
fn push_candidate(candidates: &mut Vec<RestoreCandidate>, id: &str, millis: Option<u64>) {
    if !candidates.iter().any(|candidate| candidate.id == id) {
        candidates.push(RestoreCandidate {
            id: id.to_string(),
            millis,
        });
    }
}

/// A listed checkpoint's creation time by id.
fn listed_millis(listed: &[BotCheckpoint], id: &str) -> Option<u64> {
    listed
        .iter()
        .find(|checkpoint| checkpoint.id == id)
        .map(checkpoint_millis)
}

/// Poll every 500 ms while a boot or resume is likely to finish, then
/// ease off to 2 s: VM boot and resume take seconds, and every poll is a
/// platform API call.
async fn sleep_poll(started: Instant, deadline: Instant) -> Result<()> {
    let now = Instant::now();
    if now >= deadline {
        bail!("bot operation timed out");
    }
    let elapsed = now - started;
    let delay = if elapsed < Duration::from_secs(5) {
        Duration::from_millis(500)
    } else if elapsed < Duration::from_secs(20) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(2)
    };
    tokio::time::sleep(delay.min(deadline - now)).await;
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
