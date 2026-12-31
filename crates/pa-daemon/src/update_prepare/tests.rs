use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Wake, Waker};

use super::*;
use pa_types::daemon::{update_marker_path, update_roster_path, UpdateSupervisorIdentity};
use serde_json::Map;

fn budget() -> UpdateTimeoutBudget {
    // CI-scale budgets keep every test sub-second.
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
    // The stop budget is owned by the graceful-stop slice; no further op applies.
    assert_eq!(coordinator.drain_complete(&id("u1")), PrepareOp::NotActive);
}

#[test]
fn illegal_transitions_and_wrong_ids_do_not_apply() {
    let coordinator = PrepareCoordinator::new();
    let budget = budget();
    coordinator.begin(id("u1"), 1_000, &budget);
    // Snapshot before drain is an illegal transition (driver bug), not a silent jump.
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
    // The stop driver's abandon takes Stopping (and only Stopping).
    let abort = coordinator
        .abandon_stopping(&id("u1"))
        .expect("abandon takes Stopping");
    assert_eq!(abort.update_id, id("u1"));
    assert_eq!(abort.reason, AbortReason::UpdateAbandoned);
    assert!(abort.delete_prepared);
    assert_eq!(coordinator.active_state(), None);
    assert!(coordinator.abandon_stopping(&id("u1")).is_none());
    // A Prepared (not Stopping) transaction is not abandonable by this op.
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
    // Spec §5/I1: a coordinator dying after the ack leaves at worst a
    // Prepared transaction; the durable marker expires it.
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
    // The 1 h prepare deadline stays in the future; the marker expiry (1_100) is past.
    let budget = UpdateTimeoutBudget {
        prepare_ms: 3_600_000,
        prepared_expiry_ms: 100,
        ..UpdateTimeoutBudget::default()
    };

    // Idle parks with zero wakes: a day of paused time is silent.
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    tokio::time::advance(Duration::from_hours(24)).await;
    assert_eq!(woken(), 0);

    // Armed on the prepare deadline: silent for 600 s (an in-flight 1 Hz loop would wake here).
    coordinator.begin(id("u1"), now_ms(), &budget);
    assert_eq!(woken(), 1);
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(woken(), 1);

    // Only a budget move wakes: the ack swaps the deadline for the marker expiry.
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
    // Not after the dropped 1 h deadline (the wheel may tick 1 ms for a zero sleep).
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
    // Once committed (Stopping), the driver can no longer abort it.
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
    // Reads and attach always pass, whatever the state.
    for read_only in [
        "list",
        "attach",
        "get_state",
        "get_messages",
        "wait_for_idle",
    ] {
        assert!(!update_gate_refuses(PrepareState::Prepared, read_only));
    }
    // Mutations are refused in every active state.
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
    // The TS drain commands pass during Draining and only then.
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
    // The written marker's expires_at must make the pa-types verdict flip
    // exactly at the same instant.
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
    // Deleting twice is fine (self-expiry + coordinator cleanup).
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
    // One mutation still in flight: the wait parks until it ends.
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
    // Deadline path: a stuck mutation times out with the TS message.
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
