use serde_json::Value;

use crate::protocol::DaemonSessionClosedReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillCloseReason {
    Killed,
    Shutdown,
    Replaced,
}

impl KillCloseReason {
    pub(crate) fn from_payload(payload: &Value) -> Self {
        match payload.get("rlmCloseReason").and_then(Value::as_str) {
            Some("shutdown") => Self::Shutdown,
            Some("replaced") => Self::Replaced,
            _ => Self::Killed,
        }
    }

    pub(crate) fn session_closed_reason(self) -> DaemonSessionClosedReason {
        match self {
            Self::Killed => DaemonSessionClosedReason::Killed,
            Self::Shutdown => DaemonSessionClosedReason::Shutdown,
            Self::Replaced => DaemonSessionClosedReason::Replaced,
        }
    }

    pub(crate) fn recovery_operation(self) -> &'static str {
        match self {
            Self::Killed => "killed",
            Self::Shutdown => "shutdown",
            Self::Replaced => "replaced",
        }
    }
}
pub const WORKER_ROLE_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER";
pub const WORKER_TOKEN_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_TOKEN";
pub const WORKER_INSTANCE_ID_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_INSTANCE_ID";
pub const WORKER_ACTIVE_SESSION_ID_ENV: &str =
    "PRIME_AGENT_INTERNAL_DAEMON_WORKER_ACTIVE_SESSION_ID";
pub const WORKER_CWD_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_CWD";
pub const WORKER_SUPERVISOR_SOCKET_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_SUPERVISOR_SOCKET";
pub const WORKER_RECOVERY_JOURNAL_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_RECOVERY_JOURNAL";
pub const WORKER_SCRIPT_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_SCRIPT";
pub const WORKER_DECISION_CHILD_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_DECISION_CHILD";
pub const WORKER_SOCKET_ENV: &str = "PRIME_AGENT_INTERNAL_DAEMON_WORKER_SOCKET";
pub const WORKER_TELEMETRY_DISABLED_ENV: &str =
    "PRIME_AGENT_INTERNAL_DAEMON_WORKER_TELEMETRY_DISABLED";
pub const WORKER_SUPERVISOR_LOST_EXIT_MS_ENV: &str =
    "PRIME_AGENT_INTERNAL_WORKER_SUPERVISOR_LOST_EXIT_MS";

const INHERITED_WORKER_ENV: &[&str] = &[
    WORKER_ROLE_ENV,
    WORKER_TOKEN_ENV,
    WORKER_INSTANCE_ID_ENV,
    WORKER_ACTIVE_SESSION_ID_ENV,
    WORKER_CWD_ENV,
    WORKER_SUPERVISOR_SOCKET_ENV,
    WORKER_SOCKET_ENV,
    WORKER_RECOVERY_JOURNAL_ENV,
    WORKER_SCRIPT_ENV,
    WORKER_DECISION_CHILD_ENV,
    WORKER_TELEMETRY_DISABLED_ENV,
    crate::lease::SESSION_LEASE_OWNER_ID_ENV,
    pa_core::kernel::orphan_journal::ORPHAN_PROCESS_JOURNAL_ENV,
];

pub fn strip_inherited_worker_env() {
    for key in INHERITED_WORKER_ENV {
        std::env::remove_var(key);
    }
}
