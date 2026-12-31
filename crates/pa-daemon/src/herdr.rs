//! The built-in Herdr connector: session-scoped pane state reporting.
//!
//! Herdr (<https://herdr.dev>) is a terminal workspace manager: it owns
//! panes and exports the pane's identity in the environment
//! (`HERDR_ENV=1`, `HERDR_PANE_ID`, `HERDR_SOCKET_PATH` — the socket of
//! its pane-state API) for the processes running inside them. This module
//! reports this session's lifecycle state (`working` / `blocked` /
//! `idle`) to that socket, so a Herdr pane shows its Prime Agent session
//! as live, done, or stuck — the in-tree counterpart of the TS
//! `herdr-agent-state.ts` extension (`herdr integration install pi` also
//! writes one; the built-in ships so the pane reports out of the box).
//!
//! Session-scoped by construction, not by boot context: the pane
//! identity never comes from this process's ambient environment. The
//! client that owns the pane sends the allowlisted `HERDR_*` vars on the
//! session `create` (TS `DAEMON_CLIENT_ENV_KEYS`), the supervisor rides
//! them on the worker's durable create command, and the worker resolves
//! them from the create payload here. Every session is its own worker
//! process, so its reporter owns its pane alone: a daemon (supervisor)
//! booted outside Herdr, or in one Herdr tab, cannot bleed its boot
//! context into sessions later created in other panes — the TS bug
//! class this port does not reproduce.
//!
//! The wire contract (one JSON line per request, closed after the first
//! response byte, an error, or 500 ms):
//!
//! ```json
//! {"id":"herdr:pi:<ms>:<rand>","method":"pane.report_agent","params":{"pane_id":"<HERDR_PANE_ID>","source":"herdr:pi","agent":"prime-agent","state":"working","seq":1780000000000000,"agent_session_path":"/home/me/.prime/agent/sessions/<id>.jsonl"}}
//! {"id":"herdr:pi:release:<ms>:<rand>","method":"pane.release_agent","params":{"pane_id":"…","source":"herdr:pi","agent":"prime-agent","seq":1780000000000001}}
//! ```
//!
//! `message` rides only blocked reports. `seq` is per-process monotonic
//! (seeded `now_ms * 1000`; a successor reporter after a session
//! replacement never restarts below a used value — Herdr drops
//! lower-seq reports per source, which would stick a pane at working).

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

/// The allowlist of client env vars the connector consumes (TS
/// `DAEMON_CLIENT_ENV_KEYS` — the shared wire contract, in `pa-types` so
/// clients and the daemon read one list).
pub use pa_types::daemon::herdr_env::filter_client_env;

/// The tuning env for the idle debounce (a turn that ends with queued
/// work reports idle only after this window, so a pane does not flicker
/// done -> working between queued turns).
const IDLE_DEBOUNCE_ENV: &str = "HERDR_PI_IDLE_DEBOUNCE_MS";
/// The tuning env for the retry grace (an error-ended turn holds
/// `working` this long before settling to `blocked`, so an immediate
/// retry never shows the pane as stuck).
const RETRY_GRACE_ENV: &str = "HERDR_PI_RETRY_GRACE_MS";
const DEFAULT_IDLE_DEBOUNCE_MS: u64 = 250;
const DEFAULT_RETRY_GRACE_MS: u64 = 2500;
/// The reporter identity on every report (TS main `herdr:pi` source;
/// `herdr integration install pi` reports under the same pair).
pub(crate) const HERDR_SOURCE: &str = "herdr:pi";
pub(crate) const HERDR_AGENT: &str = "prime-agent";

/// The Herdr socket target (TS `herdrSocketTarget`): Herdr exports a
/// Unix-style socket path; on Windows that dials the local named-pipe
/// namespace, so map it into `\\.\pipe\` (an already-namespaced path
/// passes through unchanged).
pub fn herdr_socket_target(socket_path: &str, windows: bool) -> String {
    if !windows {
        return socket_path.to_string();
    }
    let lowered = socket_path.to_lowercase();
    if lowered.starts_with("\\\\.\\pipe\\") || lowered.starts_with("\\\\?\\pipe\\") {
        return socket_path.to_string();
    }
    format!("\\\\.\\pipe\\{socket_path}")
}

/// Parse a non-negative millisecond duration env (invalid or negative
/// values fall back to the default, exactly like the TS).
fn parse_duration_env(env: &BTreeMap<String, String>, key: &str, fallback_ms: u64) -> Duration {
    env.get(key)
        .and_then(|raw| raw.parse::<u64>().ok())
        // The JS bound (`setTimeout` saturates at 2^31 - 1 ms): a hostile
        // or runaway tuning value cannot overflow the deadline additions
        // (`Instant + Duration` panics on overflow, which would kill the
        // reporter task before it could report or release the pane).
        .map(|ms| ms.min(TUNING_MAX_MS))
        .map_or(Duration::from_millis(fallback_ms), Duration::from_millis)
}

/// The ceiling for the tuning envs (the JS `setTimeout` saturation bound).
const TUNING_MAX_MS: u64 = 2_147_483_647;

/// The resolved pane identity and tuning for one session's reporter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HerdrConfig {
    socket_path: String,
    pane_id: String,
    idle_debounce: Duration,
    retry_grace: Duration,
}

impl HerdrConfig {
    /// Resolve the reporter config from a received env map. `None` when
    /// this session does not run inside a Herdr pane (`HERDR_ENV` unset,
    /// not `"1"`, or the socket/pane identity is missing — TS parity: the
    /// connector is a complete no-op then, so it is safe to always load).
    pub(crate) fn from_env(env: &BTreeMap<String, String>) -> Option<Self> {
        if env.get("HERDR_ENV").map(String::as_str) != Some("1") {
            return None;
        }
        let socket_path = env.get("HERDR_SOCKET_PATH")?.trim();
        let pane_id = env.get("HERDR_PANE_ID")?.trim();
        if socket_path.is_empty() || pane_id.is_empty() {
            return None;
        }
        Some(Self {
            socket_path: socket_path.to_string(),
            pane_id: pane_id.to_string(),
            idle_debounce: parse_duration_env(env, IDLE_DEBOUNCE_ENV, DEFAULT_IDLE_DEBOUNCE_MS),
            retry_grace: parse_duration_env(env, RETRY_GRACE_ENV, DEFAULT_RETRY_GRACE_MS),
        })
    }
}

/// The session reference a report carries (TS `agent_session_path` /
/// `agent_session_id`): the session file when the session has one,
/// otherwise the session id (`--no-session` and unfilled files).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct HerdrSessionRef {
    path: Option<String>,
    id: Option<String>,
}

impl HerdrSessionRef {
    pub(crate) fn new(path: Option<String>, id: Option<String>) -> Self {
        Self { path, id }
    }
}

mod pane_api;
mod reporter;
pub(crate) use reporter::HerdrReporter;

/// The resume argv a report carries (the one gap herdr's contract names
/// for a custom source: a reported resume command lets herdr restore the
/// pane's session natively — `herdr` records it because the state report
/// holds the pane, and restores it into the pane's shell). Herdr's
/// validation is strict — a bare command name, a bounded length, no
/// apostrophes or control characters — so a reference that cannot ride
/// the command safely is omitted rather than refused.
pub(crate) fn valid_resume_argv(target: Option<&str>) -> Option<Vec<String>> {
    let target = target?.trim();
    if target.is_empty() || target.contains('\'') || target.chars().any(char::is_control) {
        return None;
    }
    let argv = ["prime-agent", "--resume", target]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<String>>();
    let total: usize = argv.iter().map(String::len).sum::<usize>() + argv.len();
    if argv.len() > 64 || total > 8192 {
        return None;
    }
    Some(argv)
}

/// The error hold's message (the TS `errorHoldMessage`): the terminal
/// assistant row's provider error, when the run's last assistant row
/// ended in `stopReason: "error"`.
pub(crate) fn error_hold_message(messages: &[Value]) -> Option<String> {
    let last_assistant = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
    let assistant = last_assistant?;
    if assistant.get("stopReason").and_then(Value::as_str) != Some("error") {
        return None;
    }
    let message = assistant
        .get("errorMessage")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("provider error");
    Some(message.to_string())
}

// Unix-only tests: the fake server binds a unix socket and the fence
// cases use unix symlink identity (the windows pipe arm's connect-time ACL
// model has no lstat equivalent to exercise here).
#[cfg(all(test, unix))]
mod tests;
