use super::{valid_resume_argv, HerdrSessionRef, HERDR_AGENT, HERDR_SOURCE};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
// AtomicBool feeds the unix-gated SOCKET_REFUSAL_LOGGED static only.
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The send timeout: one line, then close after the first response byte,
/// an error, or this window (the TS `finish` arm).
const SEND_TIMEOUT_MS: u64 = 500;

/// The pane states Herdr understands (TS `AgentState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PaneState {
    Working,
    Blocked,
    Idle,
}

impl PaneState {
    fn wire_name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Idle => "idle",
        }
    }
}

/// The process-global report sequence (TS's module-level `reportSeq`):
/// seeded at `now_ms * 1000` and never restarting below a used value, so
/// a replacement reporter (a session swap in this same worker process)
/// cannot drop to a seq Herdr already saw.
static REPORT_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_ms_x1000() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
        .saturating_mul(1000)
}

pub(super) fn next_report_seq_with(seq: &AtomicU64, floor: u64) -> u64 {
    let mut current = seq.load(Ordering::Relaxed);
    if current == 0 {
        // First use this process: seed at the floor. The CAS loser must
        // ADVANCE through the same loop as everyone else — returning
        // `seeded + 1` without storing it let the next caller mint the
        // same value (a duplicate seq herdr may drop).
        match seq.compare_exchange(0, floor, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return floor,
            Err(seeded) => current = seeded,
        }
    }
    loop {
        let next = (current + 1).max(floor);
        match seq.compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => current = seen,
        }
    }
}

pub(super) fn next_report_seq() -> u64 {
    next_report_seq_with(&REPORT_SEQ, now_ms_x1000())
}

/// The wire request for one pane state report (the TS `sendState` shape:
/// `message` rides only blocked reports; the session reference is
/// `agent_session_path` when the session has a file, `agent_session_id`
/// otherwise).
pub(super) fn report_request(
    pane_id: &str,
    report_state: PaneState,
    message: Option<&str>,
    session_ref: &HerdrSessionRef,
    seq: u64,
) -> Value {
    let mut params = Map::new();
    params.insert("pane_id".to_string(), json!(pane_id));
    params.insert("source".to_string(), json!(HERDR_SOURCE));
    params.insert("agent".to_string(), json!(HERDR_AGENT));
    params.insert("state".to_string(), json!(report_state.wire_name()));
    if let Some(message) = message {
        params.insert("message".to_string(), json!(message));
    }
    params.insert("seq".to_string(), json!(seq));
    let mut resume_target = None;
    if let Some(path) = &session_ref.path {
        params.insert("agent_session_path".to_string(), json!(path));
        resume_target = Some(path.clone());
    } else if let Some(id) = &session_ref.id {
        params.insert("agent_session_id".to_string(), json!(id));
        resume_target = Some(id.clone());
    }
    if let Some(resume) = valid_resume_argv(resume_target.as_deref()) {
        params.insert("resume_argv".to_string(), json!(resume));
    }
    json!({
        "id": format!("{HERDR_SOURCE}:{}:{}", now_ms_x1000() / 1000, rand_suffix()),
        "method": "pane.report_agent",
        "params": Value::Object(params),
    })
}

/// The wire request releasing the pane (the quit close's last write).
pub(super) fn release_request(pane_id: &str, seq: u64) -> Value {
    json!({
        "id": format!("{HERDR_SOURCE}:release:{}:{}", now_ms_x1000() / 1000, rand_suffix()),
        "method": "pane.release_agent",
        "params": {
            "pane_id": pane_id,
            "source": HERDR_SOURCE,
            "agent": HERDR_AGENT,
            "seq": seq,
        },
    })
}

/// A short random suffix for request ids (the TS
/// `Math.random().toString(36).slice(2)`): collisions only pair two
/// requests from the same millisecond, and Herdr treats ids as opaque.
fn rand_suffix() -> String {
    let random = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::from(since.subsec_nanos()));
    format!("{random:x}")
}

/// The pane-socket trust fence (the operator's hardening for the
/// client-supplied socket target): before the reporter connects, the
/// target must lstat (no symlink follow) as a Unix socket owned by THIS
/// process's own effective uid. A regular file, a symlink (even one
/// pointing at a legitimate socket), or a socket another user owns
/// never reports — the session simply stays unreported. The normal case
/// passes unchanged: Herdr's own socket under the user's runtime
/// directory is that user's own socket (TS parity). Named pipes on
/// Windows keep their connect-time ACL model (no lstat to check).
#[cfg(unix)]
static SOCKET_REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

/// The fence's pure decision (unit-testable without `chown`): the
/// metadata must be a socket owned by `own_uid`.
#[cfg(unix)]
pub(super) fn pane_socket_is_ownable(metadata: &std::fs::Metadata, own_uid: u32) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    metadata.file_type().is_socket() && metadata.uid() == own_uid
}

/// This process's effective uid, std-only (the crate forbids unsafe
/// code, so no direct `geteuid`): a file the process creates is owned by
/// its effective uid — the temp file's owner is exactly the uid the
/// fence compares against, which is also the uid a socket this process
/// would bind would carry. Cached once per process.
#[cfg(unix)]
pub(super) fn effective_uid() -> Option<u32> {
    static UID: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *UID.get_or_init(|| probe_effective_uid(&std::env::temp_dir()))
}

/// The uid probe itself: `None` when the probe file cannot be created or
/// read — the fence FAILS CLOSED on `None` (it must never fall back to
/// uid 0, which would accept a root-owned socket).
#[cfg(unix)]
pub(super) fn probe_effective_uid(dir: &std::path::Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let probe = dir.join(format!("pa-herdr-uid-probe-{}", uuid::Uuid::new_v4()));
    let uid = std::fs::File::create(&probe)
        .and_then(|file| file.metadata())
        .map(|metadata| metadata.uid())
        .ok();
    let _ = std::fs::remove_file(&probe);
    uid
}

/// The fence's verdict for one send.
// Only `Accepted` is constructed on Windows (named pipes keep their
// connect-time ACL model; the fence is unix-only).
#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "Windows uses named-pipe ACLs, so the Unix fence verdicts are unused."
    )
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FenceVerdict {
    /// The target is this process's own socket: the send may connect.
    Accepted,
    /// The target is missing or fails the ownership check: this send
    /// is refused (the cheap lstat re-checks on the next send).
    Rejected,
    /// The lstat itself hung past the 500 ms bound: the reporter never
    /// spawns another (a blocking-pool thread the runtime cannot
    /// cancel) — it fails closed for the rest of its life.
    TimedOut,
}

#[cfg(unix)]
pub(super) async fn pane_socket_acceptable(socket_target: &str) -> FenceVerdict {
    // The lstat is a blocking syscall on a CLIENT-SUPPLIED path — it
    // moves off the async runtime (spawn_blocking) under the same
    // 500 ms bound as every other phase, so a pathological target (a
    // hung mount) cannot stall the reporter task, and a hung check is
    // never repeated (the pool thread cannot be cancelled).
    let target = socket_target.to_string();
    let checked = tokio::time::timeout(
        Duration::from_millis(SEND_TIMEOUT_MS),
        tokio::task::spawn_blocking(move || pane_socket_acceptable_blocking(&target)),
    )
    .await;
    match checked {
        Ok(Ok(true)) => FenceVerdict::Accepted,
        Ok(Ok(false)) => FenceVerdict::Rejected,
        Ok(Err(_)) | Err(_) => FenceVerdict::TimedOut,
    }
}

#[cfg(windows)]
// The async stays for the shared call site (the unix arm awaits); the
// windows pipe arm needs no await for its connect-time ACL verdict.
#[allow(
    clippy::unused_async,
    reason = "The shared call site awaits the Unix fence; Windows has no asynchronous fence work."
)]
pub(super) async fn pane_socket_acceptable(_socket_target: &str) -> FenceVerdict {
    // Named pipes carry their own ACL model at connect time.
    FenceVerdict::Accepted
}

/// The fence's blocking decision (runs on the blocking pool): lstat the
/// target, and accept only a socket this process's own uid owns.
#[cfg(unix)]
fn pane_socket_acceptable_blocking(socket_target: &str) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(socket_target) else {
        // A target that does not exist (yet) NEVER connects: passing it
        // through to the connect would open a check-then-use window (a
        // target created between the lstat and the connect bypasses the
        // fence). Refusing is wire-identical (the connect on a missing
        // path failed anyway) and the cheap NotFound lstat re-checks on
        // every send, so reporting starts the moment the socket appears.
        return false;
    };
    // A probe that cannot resolve the uid fails CLOSED (no report) —
    // falling back to uid 0 would accept a root-owned socket.
    let acceptable = effective_uid().is_some_and(|uid| pane_socket_is_ownable(&metadata, uid));
    if !acceptable
        && SOCKET_REFUSAL_LOGGED
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        // Log once per process (the pane state API is best-effort; a
        // hostile or misconfigured target must not spam the daemon log).
        eprintln!(
            "herdr: the pane socket target {socket_target} failed the ownership fence — this session stays unreported"
        );
    }
    acceptable
}

/// Send one request line: connect, write, and finish on the first
/// response byte, an error, a close, or the 500 ms window (the TS
/// `sendRequest`). Failures are silent — the pane state API is
/// best-effort, and a down daemon must never wedge a session.
pub(super) async fn send_request(socket_target: &str, request: Value) -> bool {
    // Every phase of the one-shot request is time-bounded — connect,
    // write, and the response's first byte — so a wedged peer (a socket
    // that accepts but never reads) can never stall the reporter task
    // and starve later states or the release.
    let connected = tokio::time::timeout(
        Duration::from_millis(SEND_TIMEOUT_MS),
        pa_types::platform::transport::connect_transport(std::path::Path::new(socket_target)),
    )
    .await;
    let Ok(Ok(stream)) = connected else {
        return false;
    };
    let (mut reader, mut writer) = stream.split();
    let line = format!("{request}\n");
    let written = tokio::time::timeout(
        Duration::from_millis(SEND_TIMEOUT_MS),
        writer.write_all(line.as_bytes()),
    )
    .await;
    if !matches!(written, Ok(Ok(()))) {
        return false;
    }
    let _ = writer.shutdown().await;
    let mut byte = [0u8; 1];
    let _ = tokio::time::timeout(
        Duration::from_millis(SEND_TIMEOUT_MS),
        reader.read_exact(&mut byte),
    )
    .await;
    // The request left the process (best-effort: whether the peer read
    // it is unknowable, but the write succeeded).
    true
}
