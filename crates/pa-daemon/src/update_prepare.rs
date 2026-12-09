use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use pa_types::daemon::{
    is_daemon_mutating_command, is_update_drain_command, socket_update_dir,
    update_prepared_dir as prepared_dir_of, UpdateId, UpdatePreparedMarker, UpdateRoster,
    UpdateTimeoutBudget,
};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::util::{iso_from_unix_ms, now_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepareState {
    Draining,
    Fenced,
    Snapshotted,
    Prepared,
    Stopping,
}

impl PrepareState {
    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            PrepareState::Draining => "draining",
            PrepareState::Fenced => "fenced",
            PrepareState::Snapshotted => "snapshotted",
            PrepareState::Prepared => "prepared",
            PrepareState::Stopping => "stopping",
        }
    }

    fn has_prepared_artifacts(self) -> bool {
        matches!(
            self,
            PrepareState::Snapshotted | PrepareState::Prepared | PrepareState::Stopping
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AbortReason {
    PrepareDeadlineExceeded,
    PreparedExpired,
    UpdateAbandoned,
}

impl AbortReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            AbortReason::PrepareDeadlineExceeded => "prepare_deadline_exceeded",
            AbortReason::PreparedExpired => "prepared_expired",
            AbortReason::UpdateAbandoned => "update_abandoned",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AbortOutcome {
    pub(crate) update_id: UpdateId,
    pub(crate) delete_prepared: bool,
    pub(crate) reason: AbortReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrepareTransaction {
    update_id: UpdateId,
    state: PrepareState,
    accepted_at_ms: u64,
    prepare_deadline_ms: u64,
    marker_expires_at_ms: Option<u64>,
}

impl PrepareTransaction {
    fn begin(update_id: UpdateId, now_ms: u64, budget: &UpdateTimeoutBudget) -> Self {
        PrepareTransaction {
            update_id,
            state: PrepareState::Draining,
            accepted_at_ms: now_ms,
            prepare_deadline_ms: now_ms + budget.prepare_ms,
            marker_expires_at_ms: None,
        }
    }

    fn watchdog(&self) -> Option<(u64, AbortReason)> {
        match self.state {
            PrepareState::Draining | PrepareState::Fenced | PrepareState::Snapshotted => Some((
                self.prepare_deadline_ms,
                AbortReason::PrepareDeadlineExceeded,
            )),
            PrepareState::Prepared => self
                .marker_expires_at_ms
                .map(|expires_at_ms| (expires_at_ms, AbortReason::PreparedExpired)),
            PrepareState::Stopping => None,
        }
    }

    fn drain_complete(&mut self) -> Result<PrepareState> {
        self.transition(PrepareState::Fenced, "drain_complete")
    }

    fn snapshot_written(
        &mut self,
        now_ms: u64,
        budget: &UpdateTimeoutBudget,
    ) -> Result<PrepareState> {
        self.marker_expires_at_ms = Some(marker_expiry_ms(now_ms, budget));
        self.transition(PrepareState::Snapshotted, "snapshot_written")
    }

    fn prepare_acked(&mut self) -> Result<PrepareState> {
        self.transition(PrepareState::Prepared, "prepare_acked")
    }

    fn commit(&mut self) -> Result<PrepareState> {
        self.transition(PrepareState::Stopping, "commit")
    }

    fn transition(&mut self, to: PrepareState, op: &'static str) -> Result<PrepareState> {
        let legal = matches!(
            (self.state, to),
            (PrepareState::Draining, PrepareState::Fenced)
                | (PrepareState::Fenced, PrepareState::Snapshotted)
                | (PrepareState::Snapshotted, PrepareState::Prepared)
                | (PrepareState::Prepared, PrepareState::Stopping)
        );
        if !legal {
            bail!(
                "illegal prepare transition {op}: {} -> {}",
                self.state.wire_name(),
                to.wire_name()
            );
        }
        self.state = to;
        Ok(to)
    }

    fn update_id(&self) -> &UpdateId {
        &self.update_id
    }

    fn state(&self) -> PrepareState {
        self.state
    }

    fn accepted_at_ms(&self) -> u64 {
        self.accepted_at_ms
    }
}

pub(crate) fn marker_expiry_ms(now_ms: u64, budget: &UpdateTimeoutBudget) -> u64 {
    now_ms + budget.prepared_expiry_ms
}

pub(crate) fn marker_expires_at_iso(now_ms: u64, budget: &UpdateTimeoutBudget) -> String {
    iso_from_unix_ms(marker_expiry_ms(now_ms, budget))
}

#[derive(Debug, Default)]
pub(crate) struct PrepareCoordinator {
    inner: Mutex<Option<PrepareTransaction>>,
    watchdog_moved: tokio::sync::Notify,
}

pub(crate) enum BeginOutcome {
    Started {
        accepted_at_ms: u64,
        prepare_deadline_ms: u64,
    },
    AlreadyActive {
        state: PrepareState,
        accepted_at_ms: u64,
    },
    Refused {
        active_update_id: UpdateId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrepareOp {
    Applied(PrepareState),
    NotActive,
}

impl PrepareCoordinator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn modify<R>(&self, operation: impl FnOnce(&mut Option<PrepareTransaction>) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.as_ref().and_then(PrepareTransaction::watchdog);
        let output = operation(&mut inner);
        if inner.as_ref().and_then(PrepareTransaction::watchdog) != before {
            self.watchdog_moved.notify_one();
        }
        output
    }

    pub(crate) fn begin(
        &self,
        update_id: UpdateId,
        now_ms: u64,
        budget: &UpdateTimeoutBudget,
    ) -> BeginOutcome {
        self.modify(|inner| match inner.as_ref() {
            Some(active) if *active.update_id() == update_id => BeginOutcome::AlreadyActive {
                state: active.state(),
                accepted_at_ms: active.accepted_at_ms(),
            },
            Some(active) => BeginOutcome::Refused {
                active_update_id: active.update_id().clone(),
            },
            None => {
                let transaction = PrepareTransaction::begin(update_id, now_ms, budget);
                let outcome = BeginOutcome::Started {
                    accepted_at_ms: transaction.accepted_at_ms(),
                    prepare_deadline_ms: transaction.prepare_deadline_ms,
                };
                *inner = Some(transaction);
                outcome
            }
        })
    }

    pub(crate) fn abort_if_expired(&self, now_ms: u64) -> Option<AbortOutcome> {
        self.modify(|inner| {
            let (deadline_ms, reason) = inner.as_ref()?.watchdog()?;
            if now_ms < deadline_ms {
                return None;
            }
            take_locked(inner, reason)
        })
    }

    pub(crate) fn abort(&self, update_id: &UpdateId) -> Option<AbortOutcome> {
        self.modify(|inner| match inner.as_ref() {
            Some(active) if *active.update_id() == *update_id => {
                if active.state() == PrepareState::Stopping {
                    return None;
                }
                take_locked(inner, AbortReason::PrepareDeadlineExceeded)
            }
            _ => None,
        })
    }

    pub(crate) fn drain_complete(&self, update_id: &UpdateId) -> PrepareOp {
        self.apply(update_id, PrepareTransaction::drain_complete)
    }

    pub(crate) fn snapshot_written(
        &self,
        update_id: &UpdateId,
        now_ms: u64,
        budget: &UpdateTimeoutBudget,
    ) -> PrepareOp {
        self.apply(update_id, |transaction| {
            transaction.snapshot_written(now_ms, budget)
        })
    }

    pub(crate) fn prepare_acked(&self, update_id: &UpdateId) -> PrepareOp {
        self.apply(update_id, PrepareTransaction::prepare_acked)
    }

    pub(crate) fn commit(&self, update_id: &UpdateId) -> PrepareOp {
        self.modify(|inner| {
            let Some(transaction) = inner.as_mut() else {
                return PrepareOp::NotActive;
            };
            if *transaction.update_id() != *update_id {
                return PrepareOp::NotActive;
            }
            if transaction.state() == PrepareState::Stopping {
                return PrepareOp::Applied(PrepareState::Stopping);
            }
            match transaction.commit() {
                Ok(state) => PrepareOp::Applied(state),
                Err(_) => PrepareOp::NotActive,
            }
        })
    }

    pub(crate) fn abandon_stopping(&self, update_id: &UpdateId) -> Option<AbortOutcome> {
        self.modify(|inner| match inner.as_ref() {
            Some(transaction)
                if *transaction.update_id() == *update_id
                    && transaction.state() == PrepareState::Stopping =>
            {
                take_locked(inner, AbortReason::UpdateAbandoned)
            }
            _ => None,
        })
    }

    fn apply(
        &self,
        update_id: &UpdateId,
        operation: impl FnOnce(&mut PrepareTransaction) -> Result<PrepareState>,
    ) -> PrepareOp {
        self.modify(|inner| {
            let Some(transaction) = inner.as_mut() else {
                return PrepareOp::NotActive;
            };
            if *transaction.update_id() != *update_id {
                return PrepareOp::NotActive;
            }
            match operation(transaction) {
                Ok(state) => PrepareOp::Applied(state),
                Err(_) => PrepareOp::NotActive,
            }
        })
    }

    pub(crate) async fn wait_for_expiry(&self) -> AbortOutcome {
        loop {
            let moved = self.watchdog_moved.notified();
            let watchdog = self
                .inner
                .lock()
                .unwrap()
                .as_ref()
                .and_then(PrepareTransaction::watchdog);
            let Some((deadline_ms, _)) = watchdog else {
                moved.await;
                continue;
            };
            let remaining = Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
            tokio::select! {
                () = moved => {}
                () = tokio::time::sleep(remaining) => {
                    if let Some(abort) = self.abort_if_expired(now_ms()) {
                        return abort;
                    }
                }
            }
        }
    }

    pub(crate) fn active_state(&self) -> Option<PrepareState> {
        self.inner
            .lock()
            .unwrap()
            .as_ref()
            .map(PrepareTransaction::state)
    }

    #[allow(dead_code)]
    pub(crate) fn active_update_id(&self) -> Option<UpdateId> {
        self.inner
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.update_id().clone())
    }
}

fn take_locked(
    inner: &mut Option<PrepareTransaction>,
    reason: AbortReason,
) -> Option<AbortOutcome> {
    let transaction = inner.take()?;
    Some(AbortOutcome {
        delete_prepared: transaction.state().has_prepared_artifacts(),
        update_id: transaction.update_id().clone(),
        reason,
    })
}

pub(crate) use pa_types::daemon::UPDATE_RESTART_PREPARING_MESSAGE as UPDATE_PREPARING_MESSAGE;

/// While the workers stop, attaching is refused too (with the direct-link
/// ticket, which would reach the stopping worker past this gate): a
/// reattaching client waits for the successor, or for this supervisor
/// after an abandon.
pub(crate) fn update_gate_refuses(state: PrepareState, command_type: &str) -> bool {
    if state == PrepareState::Stopping
        && matches!(
            command_type,
            "attach" | "reattach" | "get_direct_worker_transport"
        )
    {
        return true;
    }
    if !is_daemon_mutating_command(command_type) {
        return false;
    }
    !(state == PrepareState::Draining && is_update_drain_command(command_type))
}

pub(crate) fn prepared_dir(agent_dir: &Path, socket_hash: &str, update_id: &UpdateId) -> PathBuf {
    prepared_dir_of(&socket_update_dir(agent_dir, socket_hash), update_id)
}

pub(crate) fn write_prepared_artifacts(
    prepared_dir: &Path,
    roster: &UpdateRoster,
    marker: &UpdatePreparedMarker,
) -> Result<()> {
    std::fs::create_dir_all(prepared_dir)
        .with_context(|| format!("create {}", prepared_dir.display()))?;
    crate::descriptor::write_file_atomic(
        &prepared_dir.join("roster.json"),
        &serde_json::to_string_pretty(roster)?,
    )?;
    crate::descriptor::write_file_atomic(
        &prepared_dir.join("marker.json"),
        &serde_json::to_string_pretty(marker)?,
    )
}

#[allow(dead_code)]
pub(crate) fn read_prepared_marker(prepared_dir: &Path) -> Option<UpdatePreparedMarker> {
    let content = std::fs::read_to_string(prepared_dir.join("marker.json")).ok()?;
    serde_json::from_str(&content).ok()
}

pub(crate) fn delete_prepared_dir(prepared_dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(prepared_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", prepared_dir.display())),
    }
}

#[derive(Clone)]
pub(crate) struct MutationDrainLatch {
    active: watch::Sender<u64>,
}

impl MutationDrainLatch {
    pub(crate) fn new() -> Self {
        MutationDrainLatch {
            active: watch::Sender::new(0),
        }
    }

    pub(crate) fn begin(&self) {
        self.active.send_if_modified(|count| {
            *count += 1;
            true
        });
    }

    pub(crate) fn end(&self) {
        self.active.send_if_modified(|count| {
            *count = count.saturating_sub(1);
            true
        });
    }

    pub(crate) async fn wait_for_drain(&self, remaining: u64, deadline: Instant) -> Result<()> {
        const ABORT_MESSAGE: &str = "Timed out draining daemon mutations for update restart";
        let mut receiver = self.active.subscribe();
        let drained = receiver.wait_for(|count| *count <= remaining);
        if tokio::time::timeout_at(deadline, drained).await.is_err() {
            if *self.active.subscribe().borrow() <= remaining {
                return Ok(());
            }
            bail!("{ABORT_MESSAGE}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    use super::*;
    use pa_types::daemon::{update_marker_path, update_roster_path, UpdateSupervisorIdentity};
    use serde_json::Map;

    fn budget() -> UpdateTimeoutBudget {
        UpdateTimeoutBudget {
            prepare_ms: 200,
            prepared_expiry_ms: 100,
            ..UpdateTimeoutBudget::default()
        }
    }

    fn id(name: &str) -> UpdateId {
        UpdateId::from(String::from(name))
    }

    #[test]
    fn begin_is_idempotent_and_refuses_other_ids() {
        let coordinator = PrepareCoordinator::new();
        let now = 1_000;
        let budget = budget();
        let BeginOutcome::Started {
            prepare_deadline_ms,
            ..
        } = coordinator.begin(id("u1"), now, &budget)
        else {
            panic!("first begin must start");
        };
        assert_eq!(prepare_deadline_ms, now + budget.prepare_ms);
        match coordinator.begin(id("u1"), now + 50, &budget) {
            BeginOutcome::AlreadyActive {
                state,
                accepted_at_ms,
            } => {
                assert_eq!(state, PrepareState::Draining);
                assert_eq!(accepted_at_ms, now);
            }
            _ => panic!("same-id begin must be idempotent"),
        }
        match coordinator.begin(id("u2"), now + 50, &budget) {
            BeginOutcome::Refused { active_update_id } => {
                assert_eq!(active_update_id, id("u1"));
            }
            _ => panic!("other-id begin must be refused"),
        }
    }

    #[test]
    fn transitions_walk_the_spec_path() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        coordinator.begin(id("u1"), 1_000, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u1")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        assert_eq!(
            coordinator.snapshot_written(&id("u1"), 1_050, &budget),
            PrepareOp::Applied(PrepareState::Snapshotted)
        );
        assert_eq!(
            coordinator.prepare_acked(&id("u1")),
            PrepareOp::Applied(PrepareState::Prepared)
        );
        assert_eq!(
            coordinator.commit(&id("u1")),
            PrepareOp::Applied(PrepareState::Stopping)
        );
        assert_eq!(coordinator.drain_complete(&id("u1")), PrepareOp::NotActive);
    }

    #[test]
    fn illegal_transitions_and_wrong_ids_do_not_apply() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        coordinator.begin(id("u1"), 1_000, &budget);
        assert_eq!(
            coordinator.snapshot_written(&id("u1"), 1_000, &budget),
            PrepareOp::NotActive
        );
        assert_eq!(coordinator.active_state(), Some(PrepareState::Draining));
        assert_eq!(
            coordinator.drain_complete(&id("other")),
            PrepareOp::NotActive
        );
        assert_eq!(coordinator.active_state(), Some(PrepareState::Draining));
    }

    #[test]
    fn prepare_deadline_watchdog_aborts_back_to_serving() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        let now = 1_000;
        coordinator.begin(id("u1"), now, &budget);
        assert_eq!(
            coordinator.abort_if_expired(now + budget.prepare_ms - 1),
            None
        );
        assert_eq!(coordinator.active_state(), Some(PrepareState::Draining));
        let abort = coordinator
            .abort_if_expired(now + budget.prepare_ms)
            .expect("deadline abort");
        assert_eq!(abort.update_id, id("u1"));
        assert_eq!(abort.reason, AbortReason::PrepareDeadlineExceeded);
        assert!(!abort.delete_prepared);
        assert!(matches!(
            coordinator.begin(id("u1"), now + budget.prepare_ms + 1, &budget),
            BeginOutcome::Started { .. }
        ));
        assert_eq!(coordinator.active_state(), Some(PrepareState::Draining));
    }

    #[test]
    fn commit_is_idempotent_while_stopping_and_abandon_takes_it() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        coordinator.begin(id("u1"), 1_000, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u1")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        assert_eq!(
            coordinator.snapshot_written(&id("u1"), 1_050, &budget),
            PrepareOp::Applied(PrepareState::Snapshotted)
        );
        assert_eq!(
            coordinator.prepare_acked(&id("u1")),
            PrepareOp::Applied(PrepareState::Prepared)
        );
        assert_eq!(
            coordinator.commit(&id("u1")),
            PrepareOp::Applied(PrepareState::Stopping)
        );
        assert_eq!(
            coordinator.commit(&id("u1")),
            PrepareOp::Applied(PrepareState::Stopping)
        );
        let abort = coordinator
            .abandon_stopping(&id("u1"))
            .expect("abandon takes Stopping");
        assert_eq!(abort.update_id, id("u1"));
        assert_eq!(abort.reason, AbortReason::UpdateAbandoned);
        assert!(abort.delete_prepared);
        assert_eq!(coordinator.active_state(), None);
        assert!(coordinator.abandon_stopping(&id("u1")).is_none());
        coordinator.begin(id("u2"), 2_000, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u2")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        assert_eq!(
            coordinator.snapshot_written(&id("u2"), 2_050, &budget),
            PrepareOp::Applied(PrepareState::Snapshotted)
        );
        assert_eq!(
            coordinator.prepare_acked(&id("u2")),
            PrepareOp::Applied(PrepareState::Prepared)
        );
        assert!(coordinator.abandon_stopping(&id("u2")).is_none());
    }

    #[test]
    fn prepared_self_expiry_survives_coordinator_death() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        let now = 1_000;
        coordinator.begin(id("u1"), now, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u1")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        let snapshot_at = now + 10;
        assert_eq!(
            coordinator.snapshot_written(&id("u1"), snapshot_at, &budget),
            PrepareOp::Applied(PrepareState::Snapshotted)
        );
        assert_eq!(
            coordinator.prepare_acked(&id("u1")),
            PrepareOp::Applied(PrepareState::Prepared)
        );
        assert_eq!(
            coordinator.abort_if_expired(snapshot_at + budget.prepared_expiry_ms - 1),
            None
        );
        let abort = coordinator
            .abort_if_expired(snapshot_at + budget.prepared_expiry_ms)
            .expect("marker expiry abort");
        assert_eq!(abort.reason, AbortReason::PreparedExpired);
        assert!(abort.delete_prepared);
        assert_eq!(coordinator.active_state(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_wait_parks_without_timers_and_rearms_when_the_budget_moves() {
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let tally = Arc::new(WakeCount(AtomicUsize::new(0)));
        let woken = || tally.0.load(Ordering::SeqCst);
        let waker = Waker::from(Arc::clone(&tally));
        let mut cx = Context::from_waker(&waker);
        let coordinator = PrepareCoordinator::new();
        let mut wait = pin!(coordinator.wait_for_expiry());
        let budget = UpdateTimeoutBudget {
            prepare_ms: 3_600_000,
            prepared_expiry_ms: 100,
            ..UpdateTimeoutBudget::default()
        };

        assert!(wait.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_hours(24)).await;
        assert_eq!(woken(), 0);

        coordinator.begin(id("u1"), now_ms(), &budget);
        assert_eq!(woken(), 1);
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(woken(), 1);

        coordinator.drain_complete(&id("u1"));
        coordinator.snapshot_written(&id("u1"), 1_000, &budget);
        coordinator.prepare_acked(&id("u1"));
        assert_eq!(woken(), 2);
        let armed = Instant::now();
        assert_eq!(
            wait.as_mut().await,
            AbortOutcome {
                update_id: id("u1"),
                delete_prepared: true,
                reason: AbortReason::PreparedExpired,
            }
        );
        assert!(armed.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn abort_is_idempotent_and_owns_only_prepare_phases() {
        let coordinator = PrepareCoordinator::new();
        let budget = budget();
        coordinator.begin(id("u1"), 1_000, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u1")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        assert!(coordinator.abort(&id("u1")).is_some());
        assert!(coordinator.abort(&id("u1")).is_none());
        coordinator.begin(id("u2"), 2_000, &budget);
        assert_eq!(
            coordinator.drain_complete(&id("u2")),
            PrepareOp::Applied(PrepareState::Fenced)
        );
        assert_eq!(
            coordinator.snapshot_written(&id("u2"), 2_050, &budget),
            PrepareOp::Applied(PrepareState::Snapshotted)
        );
        assert_eq!(
            coordinator.prepare_acked(&id("u2")),
            PrepareOp::Applied(PrepareState::Prepared)
        );
        assert_eq!(
            coordinator.commit(&id("u2")),
            PrepareOp::Applied(PrepareState::Stopping)
        );
        assert!(coordinator.abort(&id("u2")).is_none());
        assert_eq!(coordinator.active_state(), Some(PrepareState::Stopping));
    }

    #[test]
    fn admission_gate_matches_the_ts_contract() {
        for read_only in [
            "list",
            "attach",
            "get_state",
            "get_messages",
            "wait_for_idle",
        ] {
            assert!(!update_gate_refuses(PrepareState::Prepared, read_only));
        }
        for mutating in ["prompt", "create", "kill", "shutdown", "set_model"] {
            for state in [
                PrepareState::Draining,
                PrepareState::Fenced,
                PrepareState::Snapshotted,
                PrepareState::Prepared,
            ] {
                assert!(update_gate_refuses(state, mutating), "{state:?} {mutating}");
            }
        }
        // Attaching waits out the worker stops.
        for attach in ["attach", "reattach", "get_direct_worker_transport"] {
            assert!(
                update_gate_refuses(PrepareState::Stopping, attach),
                "{attach}"
            );
        }
        assert!(!update_gate_refuses(PrepareState::Stopping, "list"));
        for drain in [
            "abort",
            "abort_bash",
            "abort_branch_summary",
            "abort_compaction",
            "abort_retry",
        ] {
            assert!(
                !update_gate_refuses(PrepareState::Draining, drain),
                "{drain}"
            );
            assert!(update_gate_refuses(PrepareState::Fenced, drain), "{drain}");
        }
    }

    #[test]
    fn marker_expiry_helpers_agree_with_pa_types_verdict() {
        let budget = budget();
        let now = 1_000;
        assert_eq!(
            marker_expiry_ms(now, &budget),
            now + budget.prepared_expiry_ms
        );
        assert_eq!(
            marker_expires_at_iso(now, &budget),
            iso_from_unix_ms(now + budget.prepared_expiry_ms)
        );
        let expires_at = marker_expires_at_iso(now, &budget);
        assert_eq!(
            pa_types::daemon::prepared_marker_expiry(
                &expires_at,
                &iso_from_unix_ms(now + budget.prepared_expiry_ms - 1)
            ),
            pa_types::daemon::PreparedMarkerExpiry::Active
        );
        assert_eq!(
            pa_types::daemon::prepared_marker_expiry(
                &expires_at,
                &iso_from_unix_ms(now + budget.prepared_expiry_ms)
            ),
            pa_types::daemon::PreparedMarkerExpiry::Expired
        );
    }

    #[test]
    fn prepared_artifact_lifecycle_is_durable_and_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prepared = dir.path().join("prepared").join("u1");
        let budget = budget();
        let now = 1_000;
        let marker = UpdatePreparedMarker {
            update_id: id("u1"),
            expires_at: marker_expires_at_iso(now, &budget),
            supervisor: UpdateSupervisorIdentity {
                pid: 42,
                process_start_id: Some(String::from("42/7")),
                generation: String::from("gen-1"),
            },
            rest: Map::default(),
        };
        let roster = UpdateRoster {
            format_version: pa_types::daemon::UPDATE_ROSTER_FORMAT_VERSION,
            update_id: id("u1"),
            socket_path: String::from("/sock"),
            created_at: iso_from_unix_ms(now),
            supervisor: marker.supervisor.clone(),
            binary: pa_types::daemon::UpdateRosterBinary {
                from_version: String::from("0.1.0"),
                to_version: String::from("0.2.0"),
            },
            sessions: Vec::new(),
            workers: Vec::new(),
            subagents: Vec::new(),
            heartbeats: Vec::new(),
            rest: Map::default(),
        };
        write_prepared_artifacts(&prepared, &roster, &marker).expect("write artifacts");
        assert!(update_roster_path(&prepared).is_file());
        assert!(update_marker_path(&prepared).is_file());
        assert_eq!(read_prepared_marker(&prepared).as_ref(), Some(&marker));
        delete_prepared_dir(&prepared).expect("delete once");
        delete_prepared_dir(&prepared).expect("delete twice");
        assert_eq!(read_prepared_marker(&prepared), None);
    }

    #[tokio::test(start_paused = true)]
    async fn mutation_drain_latch_waits_and_times_out() {
        let latch = MutationDrainLatch::new();
        latch.begin();
        latch.begin();
        latch.end();
        let waiter = {
            let latch = latch.clone();
            tokio::spawn(async move {
                latch
                    .wait_for_drain(0, Instant::now() + Duration::from_secs(10))
                    .await
            })
        };
        tokio::time::advance(Duration::from_millis(1)).await;
        latch.end();
        waiter.await.unwrap().expect("drains after end");
        latch.begin();
        let deadline = Instant::now() + Duration::from_secs(5);
        let error = latch
            .wait_for_drain(0, deadline)
            .await
            .expect_err("must time out");
        assert_eq!(
            error.to_string(),
            "Timed out draining daemon mutations for update restart"
        );
    }
}
