#[cfg(unix)]
pub(super) const DEFAULT_WORKER_CONNECT_TIMEOUT_MS: u64 = 30_000;
#[cfg(not(unix))]
pub(super) const DEFAULT_WORKER_CONNECT_TIMEOUT_MS: u64 = 90_000;
pub(super) const WORKER_AUTH_FLOOR_MS: u64 = 10_000;
pub(super) const WORKER_CONNECT_TIMEOUT_ENV: &str = "PA_DAEMON_WORKER_CONNECT_TIMEOUT_MS";
#[cfg(unix)]
pub(super) const WORKER_CONNECT_PROBE_MS: u64 = 500;
#[cfg(not(unix))]
pub(super) const WORKER_CONNECT_PROBE_MS: u64 = 2_000;
#[cfg(unix)]
pub(super) const WORKER_CONNECT_BACKOFF_MS: u64 = 1;
#[cfg(not(unix))]
pub(super) const WORKER_PROBE_BACKOFF_MIN_MS: u64 = 25;
#[cfg(not(unix))]
pub(super) const WORKER_PROBE_BACKOFF_MAX_MS: u64 = 2_000;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn windows_budgets_match_the_ts_values() {
        assert_eq!(DEFAULT_WORKER_CONNECT_TIMEOUT_MS, 90_000);
        assert_eq!(WORKER_CONNECT_PROBE_MS, 2_000);
        assert_eq!(WORKER_PROBE_BACKOFF_MIN_MS, 25);
        assert_eq!(WORKER_PROBE_BACKOFF_MAX_MS, 2_000);
    }
}
