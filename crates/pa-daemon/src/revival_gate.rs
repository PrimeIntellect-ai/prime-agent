use std::path::Path;

use pa_types::daemon::{DaemonWorkerDescriptor, DaemonWorkerLifecycle};

pub(crate) const REVIVAL_BUSY_EVIDENCE_MAX_AGE_MS: u64 = 30 * 60 * 1000;

pub(crate) const REVIVAL_CLOCK_SKEW_MS: u64 = 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RevivalVeto {
    GaveUp,
    SessionArchived,
    LiveLeaseHeld { pid: u32 },
    StaleBusyEvidence { recorded_at: String },
}

impl RevivalVeto {
    pub(crate) fn log_reason(&self) -> String {
        match self {
            RevivalVeto::GaveUp => {
                "was failed at the last give-up; not revived (reopens on the next client open)"
                    .to_string()
            }
            RevivalVeto::SessionArchived => {
                "its session is archived (stopped); not revived (reopens on the next client open)"
                    .to_string()
            }
            RevivalVeto::LiveLeaseHeld { pid } => format!(
                "a live worker (pid {pid}) holds its session lease; not revived (one owning daemon)"
            ),
            RevivalVeto::StaleBusyEvidence { recorded_at } => format!(
                "its busy evidence is stale (recorded {recorded_at}); not revived (reopens on the next client open)"
            ),
        }
    }
}

pub(crate) fn revival_veto(
    agent_dir: &Path,
    descriptor: &DaemonWorkerDescriptor,
    kept_by_update: bool,
    busy_recorded_at: Option<&str>,
) -> Option<RevivalVeto> {
    if matches!(descriptor.lifecycle, DaemonWorkerLifecycle::Failed) {
        return Some(RevivalVeto::GaveUp);
    }
    let session_file = descriptor.session_file.as_deref().map(Path::new);
    if let Some(file) = session_file {
        if session_is_archived(file) {
            return Some(RevivalVeto::SessionArchived);
        }
        if let Some(owner) = crate::lease::live_lease_owner(agent_dir, file) {
            return Some(RevivalVeto::LiveLeaseHeld { pid: owner.pid });
        }
    }
    if !kept_by_update {
        let recorded_at = busy_recorded_at?;
        let now = crate::util::now_ms();
        let fresh = crate::util::iso_to_unix_ms(recorded_at).is_some_and(|at| {
            at <= now.saturating_add(REVIVAL_CLOCK_SKEW_MS)
                && now.saturating_sub(at) <= REVIVAL_BUSY_EVIDENCE_MAX_AGE_MS
        });
        if !fresh {
            return Some(RevivalVeto::StaleBusyEvidence {
                recorded_at: recorded_at.to_string(),
            });
        }
    }
    None
}

fn session_is_archived(session_file: &Path) -> bool {
    crate::session_store::read_session_info(session_file)
        .and_then(|info| info.state)
        .is_some_and(|state| state == "archived")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{iso_from_unix_ms, now_ms};
    use serde_json::Map;

    fn descriptor(session_file: Option<&Path>) -> DaemonWorkerDescriptor {
        DaemonWorkerDescriptor {
            version: 2,
            worker_id: "w1".to_string(),
            pid: 4_194_303,
            process_start_id: None,
            socket_path: "/nonexistent/w1.sock".to_string(),
            recovery_journal_path: String::new(),
            orphan_process_journal_path: None,
            supervisor_socket_path: "/tmp/s.sock".to_string(),
            authentication_token: "token".to_string(),
            worker_instance_id: None,
            root_active_session_id: "w1".to_string(),
            owner_client_id: None,
            root_session_id: None,
            session_file: session_file.map(|p| p.to_string_lossy().to_string()),
            session_dir: None,
            telemetry_disabled: None,
            created_at: String::new(),
            updated_at: String::new(),
            lifecycle: DaemonWorkerLifecycle::Ready,
            create_command: pa_types::daemon::DurableDaemonCreateCommand {
                session_path: None,
                no_session: None,
                rest: Map::default(),
            },
            consecutive_failures: 0,
            stop_requested_at: None,
            archive_on_stop: None,
            last_failure_at: None,
            last_error: None,
            rest: Map::default(),
        }
    }

    fn session_file(state: Option<&str>) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-revival-gate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut session = crate::session_store::SessionFile::create("/work", None, 0);
        session.append_message(&serde_json::json!({
            "role": "user", "content": "hi", "timestamp": 1u64
        }));
        if let Some(state) = state {
            let _ = session.append_session_state(state);
        }
        let path = dir.join(format!("{}.jsonl", session.session_id()));
        session.set_path(path.clone());
        session.rewrite().unwrap();
        path
    }

    fn agent_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pa-revival-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fresh_busy_evidence_passes_the_gate() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms() - 1_000);
        let agent_dir = agent_dir();
        assert!(revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at)
        )
        .is_none());
    }

    #[test]
    fn stale_busy_evidence_vetoes_the_revival() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms() - 5 * 60 * 60 * 1000);
        let agent_dir = agent_dir();
        let veto = revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at),
        )
        .expect("stale busy evidence must veto");
        assert!(matches!(veto, RevivalVeto::StaleBusyEvidence { .. }));
    }

    #[test]
    fn an_unparsable_evidence_timestamp_vetoes_the_revival() {
        let file = session_file(Some("active"));
        let agent_dir = agent_dir();
        let veto = revival_veto(&agent_dir, &descriptor(Some(&file)), false, Some("when?"))
            .expect("uncertainty must not revive");
        assert!(matches!(veto, RevivalVeto::StaleBusyEvidence { .. }));
    }

    #[test]
    fn a_future_dated_evidence_timestamp_vetoes_the_revival() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms() + 2 * 60 * 60 * 1000);
        let agent_dir = agent_dir();
        let veto = revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at),
        )
        .expect("a future stamp is not freshness proof");
        assert!(matches!(veto, RevivalVeto::StaleBusyEvidence { .. }));
    }

    #[test]
    fn evidence_within_the_clock_skew_bound_still_passes() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms() + 30 * 1000);
        let agent_dir = agent_dir();
        assert!(
            revival_veto(
                &agent_dir,
                &descriptor(Some(&file)),
                false,
                Some(&recorded_at)
            )
            .is_none(),
            "a small skew is tolerated"
        );
    }

    #[test]
    fn a_kept_update_row_skips_the_freshness_bound() {
        let file = session_file(Some("active"));
        let agent_dir = agent_dir();
        assert!(
            revival_veto(&agent_dir, &descriptor(Some(&file)), true, None).is_none(),
            "the roster's kept set is the update's own point-in-time intent"
        );
    }

    #[test]
    fn the_give_up_verdict_vetoes_even_fresh_busy_evidence() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms());
        let agent_dir = agent_dir();
        let mut descriptor = descriptor(Some(&file));
        descriptor.lifecycle = DaemonWorkerLifecycle::Failed;
        let veto = revival_veto(&agent_dir, &descriptor, false, Some(&recorded_at))
            .expect("failed lifecycle must veto");
        assert!(matches!(veto, RevivalVeto::GaveUp));
    }

    #[test]
    fn the_archived_belt_vetoes_even_fresh_busy_evidence() {
        let file = session_file(Some("archived"));
        let recorded_at = iso_from_unix_ms(now_ms());
        let agent_dir = agent_dir();
        let veto = revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at),
        )
        .expect("an archived session must not revive");
        assert!(matches!(veto, RevivalVeto::SessionArchived));
    }

    #[test]
    fn the_archived_belt_vetoes_a_kept_update_row() {
        let file = session_file(Some("archived"));
        let agent_dir = agent_dir();
        let veto = revival_veto(&agent_dir, &descriptor(Some(&file)), true, None)
            .expect("the belt must veto");
        assert!(matches!(veto, RevivalVeto::SessionArchived));
    }

    #[test]
    fn a_live_foreign_lease_vetoes_the_revival() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms());
        let agent_dir = agent_dir();
        std::env::set_var(crate::lease::SESSION_LEASES_ENABLED_ENV, "1");
        let lease = crate::lease::acquire_runtime_session_lease(&file, &agent_dir);
        std::env::remove_var(crate::lease::SESSION_LEASES_ENABLED_ENV);
        let _lease = lease.expect("the test process acquires the lease");
        let veto = revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at),
        )
        .expect("a live lease must veto");
        assert!(matches!(veto, RevivalVeto::LiveLeaseHeld { .. }));
    }

    #[test]
    fn a_released_lease_does_not_veto() {
        let file = session_file(Some("active"));
        let recorded_at = iso_from_unix_ms(now_ms());
        let agent_dir = agent_dir();
        std::env::set_var(crate::lease::SESSION_LEASES_ENABLED_ENV, "1");
        let lease = crate::lease::acquire_runtime_session_lease(&file, &agent_dir);
        std::env::remove_var(crate::lease::SESSION_LEASES_ENABLED_ENV);
        drop(lease.expect("the test process acquires the lease"));
        assert!(revival_veto(
            &agent_dir,
            &descriptor(Some(&file)),
            false,
            Some(&recorded_at)
        )
        .is_none());
    }
}
