//! The daemon's entry point to the wake-sleep refinement trigger: what the
//! trigger decides over this machine's session logs right now. It neither
//! runs a pass nor advances the watermark.

use std::path::Path;

use pa_core::refinement::wake_sleep::{self, Observation};

/// Observe the trigger for `agent_dir` and its sessions root (honoring the
/// `PRIME_AGENT_SESSION_DIR` override), logging the decision when
/// `PA_DAEMON_DEBUG` is set.
///
/// # Errors
///
/// Error when the sessions root override cannot be resolved.
pub fn observe(
    agent_dir: &Path,
    now_ms: i64,
    utc_offset_minutes: i32,
) -> anyhow::Result<Observation> {
    let sessions_root = crate::paths::sessions_dir(agent_dir)?;
    let observation = wake_sleep::observe(agent_dir, &sessions_root, now_ms, utc_offset_minutes);
    if std::env::var_os("PA_DAEMON_DEBUG").is_some() {
        let Observation { decision, scan } = &observation;
        eprintln!(
            "[wake-sleep] {decision:?} volume={:?} skipped={}",
            scan.volume, scan.skipped
        );
    }
    Ok(observation)
}
