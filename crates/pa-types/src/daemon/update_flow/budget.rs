pub const UPDATE_ENV_PREFIX: &str = "PRIME_AGENT_UPDATE_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateTimeoutBudget {
    pub download_ms: u64,
    pub download_attempts: u32,
    pub prepare_rpc_ms: u64,
    pub prepare_ms: u64,
    pub prepared_expiry_ms: u64,
    pub worker_stop_ms: u64,
    pub worker_stop_extension_ms: u64,
    pub predecessor_exit_ms: u64,
    pub activate_ms: u64,
    pub boot_ms: u64,
    pub restore_per_session_ms: u64,
    pub restore_overall_ms: u64,
}

impl Default for UpdateTimeoutBudget {
    fn default() -> Self {
        UpdateTimeoutBudget {
            download_ms: 300_000,
            download_attempts: 3,
            prepare_rpc_ms: 10_000,
            prepare_ms: 90_000,
            prepared_expiry_ms: 45_000,
            worker_stop_ms: 30_000,
            worker_stop_extension_ms: 30_000,
            predecessor_exit_ms: 30_000,
            activate_ms: 20_000,
            boot_ms: 45_000,
            restore_per_session_ms: 60_000,
            restore_overall_ms: 300_000,
        }
    }
}

impl UpdateTimeoutBudget {
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_overrides(|key| std::env::var(key).ok())
    }

    pub fn from_overrides(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let mut budget = Self::default();
        let full = |name: &str| format!("{UPDATE_ENV_PREFIX}{name}");
        let set = |name: &str, slot: &mut u64| {
            *slot = override_value(&lookup, &full(name), *slot);
        };
        set("DOWNLOAD_MS", &mut budget.download_ms);
        budget.download_attempts = override_value(
            &lookup,
            &full("DOWNLOAD_ATTEMPTS"),
            budget.download_attempts,
        );
        set("PREPARE_RPC_MS", &mut budget.prepare_rpc_ms);
        set("PREPARE_MS", &mut budget.prepare_ms);
        set("PREPARED_EXPIRY_MS", &mut budget.prepared_expiry_ms);
        set("WORKER_STOP_MS", &mut budget.worker_stop_ms);
        set(
            "WORKER_STOP_EXTENSION_MS",
            &mut budget.worker_stop_extension_ms,
        );
        set("PREDECESSOR_EXIT_MS", &mut budget.predecessor_exit_ms);
        set("ACTIVATE_MS", &mut budget.activate_ms);
        set("BOOT_MS", &mut budget.boot_ms);
        set("RESTORE_PER_SESSION_MS", &mut budget.restore_per_session_ms);
        set("RESTORE_OVERALL_MS", &mut budget.restore_overall_ms);
        budget
    }
}

fn override_value<T: std::str::FromStr>(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &str,
    current: T,
) -> T {
    lookup(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(current)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn env_overrides_apply_and_unrelated_vars_are_ignored() {
        let mut vars: HashMap<String, String> = HashMap::new();
        vars.insert("PRIME_AGENT_UPDATE_DOWNLOAD_MS".into(), "2000".into());
        vars.insert("PRIME_AGENT_UPDATE_PREPARE_MS".into(), "150".into());
        vars.insert("PRIME_AGENT_UPDATE_BOOT_MS".into(), "25".into());
        vars.insert("PRIME_AGENT_UPDATE_DOWNLOAD_ATTEMPTS".into(), "1".into());
        vars.insert("PRIME_AGENT_UNRELATED_MS".into(), "99999".into());
        vars.insert("PRIME_AGENT_UPDATE_PREPARED_EXPIRY_MS".into(), "-5".into());
        vars.insert("PRIME_AGENT_UPDATE_ACTIVATE_MS".into(), String::new());
        let lookup = |key: &str| vars.get(key).cloned();
        let b = UpdateTimeoutBudget::from_overrides(lookup);
        assert_eq!(b.download_ms, 2000);
        assert_eq!(b.download_attempts, 1);
        assert_eq!(b.prepare_ms, 150);
        assert_eq!(b.boot_ms, 25);
        assert_eq!(b.prepare_rpc_ms, 10_000);
        assert_eq!(b.worker_stop_ms, 30_000);
        let defaults = UpdateTimeoutBudget::default();
        assert_eq!(b.prepared_expiry_ms, defaults.prepared_expiry_ms);
        assert_eq!(b.activate_ms, defaults.activate_ms);
    }
}
