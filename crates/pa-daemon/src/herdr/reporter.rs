use super::pane_api::{
    next_report_seq, pane_socket_acceptable, release_request, report_request, send_request,
    FenceVerdict, PaneState,
};
use super::{herdr_socket_target, HerdrConfig, HerdrSessionRef};
use std::time::Duration;

/// One pending report: the latest state wins (the TS single-slot queue —
/// an in-flight send never blocks a newer state from replacing it).
struct PendingReport {
    state: PaneState,
    message: Option<String>,
}

/// The reporter's state machine (the TS extension's module state).
struct ReporterState {
    agent_active: bool,
    retry_hold_active: bool,
    failure_blocked: bool,
    failure_message: Option<String>,
    last_state: Option<PaneState>,
    last_message: Option<String>,
    pending: Option<PendingReport>,
    session_ref: HerdrSessionRef,
    /// The idle debounce deadline (a queued-work turn end).
    idle_deadline: Option<tokio::time::Instant>,
    /// The retry-grace deadline (an error-ended turn holding working).
    retry_deadline: Option<tokio::time::Instant>,
    /// Silenced: no further reports (a dead session that must not
    /// reclaim its pane — the replacement-failure arm).
    silenced: bool,
    /// Released: the pane was released; nothing may report after.
    released: bool,
}

/// The boundary events the worker feeds the reporter (the TS extension
/// event hooks, mapped to the worker's own boundaries).
enum Signal {
    /// `session_start` (create, replacement swap, re-create): refresh the
    /// session reference and force-publish the current state.
    SessionStarted {
        active: bool,
        session_ref: HerdrSessionRef,
    },
    /// `agent_start`: a run began — working.
    RunStarted,
    /// `agent_end`: a run ended. `error` holds the terminal assistant
    /// row's provider error (the hold arm); `more_queued` is the
    /// has-pending-messages debounce arm.
    RunEnded {
        error: Option<String>,
        more_queued: bool,
    },
    /// The engine's `auto_retry_start`: a provider failure is being
    /// retried — keep the pane working and clear any pending hold.
    RetryStarted,
    /// A quit close: drain the in-flight send, then release the pane as
    /// the last write; nothing reports after. Acked on the channel.
    Release {
        done: tokio::sync::oneshot::Sender<()>,
    },
}

/// A session's Herdr reporter. Cheap to clone; `None`-backed when the
/// session has no Herdr pane (every method is a no-op then). Cloned
/// handles share the same task, so a clone's report rides the same seq
/// chain.
#[derive(Clone, Default)]
pub(crate) struct HerdrReporter {
    tx: Option<std::sync::Arc<tokio::sync::mpsc::UnboundedSender<Signal>>>,
}

impl HerdrReporter {
    /// Start the reporter for a session resolved to a Herdr pane. The
    /// `generation` is the worker's reporter epoch (bumped on every
    /// (re)bind): the task drops signals once the shared counter has
    /// moved past its own epoch, so a replaced reporter's queued or
    /// racing boundary events cannot overwrite the successor's pane
    /// state — only the current reporter's writes reach the wire.
    pub(crate) fn start(
        config: HerdrConfig,
        session_ref: HerdrSessionRef,
        generation: u64,
        current_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(run_reporter(
            config,
            session_ref,
            generation,
            current_generation,
            rx,
        ));
        Self {
            tx: Some(std::sync::Arc::new(tx)),
        }
    }

    /// True when this reporter is live (a Herdr pane is bound).
    pub(crate) fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// `session_start`: refresh the session reference and force-publish.
    pub(crate) fn session_started(&self, active: bool, session_ref: HerdrSessionRef) {
        self.send(Signal::SessionStarted {
            active,
            session_ref,
        });
    }

    /// `agent_start`: a run began — working.
    pub(crate) fn run_started(&self) {
        self.send(Signal::RunStarted);
    }

    /// `agent_end`: a run ended (the error hold and the queued-work
    /// debounce are resolved inside the task).
    pub(crate) fn run_ended(&self, error: Option<String>, more_queued: bool) {
        self.send(Signal::RunEnded { error, more_queued });
    }

    /// `auto_retry_start`: clear any pending failure hold and keep
    /// working.
    pub(crate) fn retry_started(&self) {
        self.send(Signal::RetryStarted);
    }

    /// The quit release: stop new reports, drop the queued one, wait for
    /// the in-flight send, then release the pane as the last write.
    /// Inert (an immediate return) when the reporter is disabled.
    pub(crate) async fn release(&self) {
        let Some(tx) = &self.tx else { return };
        let (done, ack) = tokio::sync::oneshot::channel();
        if tx.send(Signal::Release { done }).is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(2000), ack).await;
        }
    }

    fn send(&self, signal: Signal) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(signal);
        }
    }
}

/// The reporter task: owns the state machine and the single-slot send
/// queue; one write in flight at a time, the latest state wins.
/// The quit release: the last write, the pending drop, then the ack.
/// The write itself is time-bounded, so the awaiting caller's timeout is
/// the exception path, not the norm.
async fn release_pane(
    state: &mut ReporterState,
    config: &HerdrConfig,
    fence_hung: &mut bool,
    done: tokio::sync::oneshot::Sender<()>,
) {
    state.released = true;
    state.pending = None;
    state.idle_deadline = None;
    state.retry_deadline = None;
    // This task serializes every write and the drain below completed
    // before the release was admitted, so the release is the last
    // write on the wire — exactly the TS ordering contract. The same
    // fence gates it: a target that never accepted reports (or a
    // check that hung) releases nothing, and the ack still fires.
    let target = herdr_socket_target(&config.socket_path, cfg!(windows));
    let reached = if *fence_hung {
        false
    } else {
        let verdict = pane_socket_acceptable(&target).await;
        if matches!(verdict, FenceVerdict::TimedOut) {
            *fence_hung = true;
        }
        matches!(verdict, FenceVerdict::Accepted)
            && send_request(&target, release_request(&config.pane_id, next_report_seq())).await
    };
    let _ = reached;
    let _ = done.send(());
}

async fn run_reporter(
    config: HerdrConfig,
    session_ref: HerdrSessionRef,
    generation: u64,
    current_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Signal>,
) {
    // A stale reporter never writes: the worker bumped the generation
    // when it installed a successor, so this task's queued or racing
    // boundary events (and its pending slot) die here — only the
    // current reporter's writes reach the wire.
    let is_stale = || current_generation.load(std::sync::atomic::Ordering::Relaxed) != generation;
    // The pane-socket fence: checked per send at the task level (never
    // inside send_request). A missing or invalid target refuses that
    // one send (the cheap lstat re-checks next time); a HUNG check
    // (the 500 ms bound) refuses every later send without spawning
    // another blocking-pool thread the runtime cannot cancel.
    let mut fence_hung = false;
    let mut state = ReporterState {
        agent_active: false,
        retry_hold_active: false,
        failure_blocked: false,
        failure_message: None,
        last_state: None,
        last_message: None,
        pending: None,
        session_ref,
        idle_deadline: None,
        retry_deadline: None,
        silenced: false,
        released: false,
    };
    loop {
        if is_stale() {
            return;
        }
        // The next timer deadline, if any: the two debounce/grace timers.
        let deadline = [state.idle_deadline, state.retry_deadline]
            .into_iter()
            .flatten()
            .min();
        tokio::select! {
            signal = rx.recv() => {
                match signal {
                    Some(Signal::Release { done }) => {
                        if is_stale() {
                            // A successor owns the pane now (the rebind
                            // bumped the epoch and its `session_start`
                            // force-published): this task must neither
                            // release nor leak the caller — the ack still
                            // fires so the quit close does not stall on
                            // the timeout.
                            let _ = done.send(());
                            return;
                        }
                        release_pane(&mut state, &config, &mut fence_hung, done).await;
                        return;
                    }
                    Some(signal) => {
                        if is_stale() {
                            return;
                        }
                        handle_signal(&mut state, signal, &config);
                    }
                    None => {
                        // The worker dropped its handle without a quit
                        // release (a failed replacement's teardown): stay
                        // silent — never reclaim a pane a successor or a
                        // released reporter owns.
                        return;
                    }
                }
            }
            () = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let now = tokio::time::Instant::now();
                if let Some(at) = state.retry_deadline {
                    if at <= now {
                        state.retry_deadline = None;
                        state.retry_hold_active = false;
                        state.failure_blocked = true;
                        publish(&mut state);
                    }
                }
                if let Some(at) = state.idle_deadline {
                    if at <= now {
                        state.idle_deadline = None;
                        publish(&mut state);
                    }
                }
            }
        }
        // Drain the single-slot queue — the TS latest-wins slot: the
        // queued state writes first, and the signals that arrived while
        // that write was in flight are absorbed after it, so only the
        // NEWEST state of a flapping run writes next (the absorbed
        // intermediates never hit the wire). Absorbing before the first
        // write would instead swallow the run's opening `working`.
        while !state.released && !state.silenced && !is_stale() {
            let Some(report) = state.pending.take() else {
                break;
            };
            let target = herdr_socket_target(&config.socket_path, cfg!(windows));
            let request = report_request(
                &config.pane_id,
                report.state,
                report.message.as_deref(),
                &state.session_ref,
                next_report_seq(),
            );
            let reached_wire = if fence_hung {
                false
            } else {
                let verdict = pane_socket_acceptable(&target).await;
                if matches!(verdict, FenceVerdict::TimedOut) {
                    fence_hung = true;
                }
                matches!(verdict, FenceVerdict::Accepted) && send_request(&target, request).await
            };
            if reached_wire {
                // The state reached the wire (best-effort): the
                // publish-dedup keys on it. A failed or refused send
                // leaves it unpublished, so it re-queues at the next
                // boundary instead of being deduped away.
                state.last_state = Some(report.state);
                state.last_message = report.message;
            }
            if is_stale() {
                return;
            }
            while let Ok(signal) = rx.try_recv() {
                match signal {
                    Signal::Release { done } => {
                        // The same fence as the select arm: a stale
                        // reporter never releases the successor's pane,
                        // and the ack still fires so the quit close does
                        // not stall on the timeout.
                        if is_stale() {
                            let _ = done.send(());
                            return;
                        }
                        release_pane(&mut state, &config, &mut fence_hung, done).await;
                        return;
                    }
                    signal => handle_signal(&mut state, signal, &config),
                }
                if is_stale() {
                    return;
                }
            }
        }
    }
}

/// Apply one boundary signal to the state machine (the TS extension's
/// event handlers).
fn handle_signal(state: &mut ReporterState, signal: Signal, config: &HerdrConfig) {
    match signal {
        Signal::SessionStarted {
            active,
            session_ref,
        } => {
            // The successor starts CLEAN: the predecessor's failure
            // block, its hold message, and both timers describe the
            // replaced session, so `desired_state` must not carry them
            // over (a fork after a provider error must not re-publish
            // the old error as the new session's state).
            state.session_ref = session_ref;
            state.agent_active = active;
            state.retry_hold_active = false;
            state.failure_blocked = false;
            state.failure_message = None;
            state.idle_deadline = None;
            state.retry_deadline = None;
            publish_force(state);
        }
        // A run start and a retry both (re)claim the pane working and
        // clear every hold: identical handlers (the TS `agent_start` and
        // the auto-retry's hold-cancel).
        Signal::RunStarted | Signal::RetryStarted => {
            state.idle_deadline = None;
            state.retry_deadline = None;
            state.retry_hold_active = false;
            state.failure_blocked = false;
            state.failure_message = None;
            state.agent_active = true;
            publish(state);
        }
        Signal::RunEnded { error, more_queued } => {
            if !state.agent_active {
                // A duplicate/late end while a retry already holds the
                // pane working must not cancel the hold with a false idle.
                return;
            }
            state.agent_active = false;
            if let Some(message) = error {
                // An error end: hold working through the grace window —
                // an immediate retry keeps the pane working; none settles
                // to blocked with the error message.
                state.idle_deadline = None;
                state.retry_hold_active = true;
                state.failure_blocked = false;
                state.failure_message = Some(message);
                publish(state);
                state.retry_deadline = Some(tokio::time::Instant::now() + config.retry_grace);
                return;
            }
            state.retry_deadline = None;
            if more_queued {
                // Queued follow-up/steer messages start another run right
                // away: debounce the idle so the pane does not flicker
                // done -> working.
                state.retry_hold_active = false;
                state.failure_blocked = false;
                state.failure_message = None;
                if state.idle_deadline.is_none() {
                    state.idle_deadline = Some(tokio::time::Instant::now() + config.idle_debounce);
                }
                return;
            }
            state.idle_deadline = None;
            state.retry_hold_active = false;
            state.failure_blocked = false;
            state.failure_message = None;
            publish(state);
        }
        Signal::Release { .. } => unreachable!("the release arm handles it"),
    }
}

/// The desired pane state (the TS `desiredState` priority: a failure
/// block > a run in flight > idle).
fn desired_state(state: &ReporterState) -> (PaneState, Option<String>) {
    if state.failure_blocked {
        return (
            PaneState::Blocked,
            state
                .failure_message
                .clone()
                .or_else(|| Some("provider error".to_string())),
        );
    }
    if state.agent_active || state.retry_hold_active {
        return (PaneState::Working, None);
    }
    (PaneState::Idle, None)
}

/// Queue the desired state when it differs from the last published one.
fn publish(state: &mut ReporterState) {
    let (next_state, next_message) = desired_state(state);
    // Dedup only against a state that actually reached the wire — a
    // never-sent state (Herdr down) must re-queue, not silently dedup
    // against the pre-wire default.
    if let Some(last_state) = state.last_state {
        if next_state == last_state && next_message == state.last_message {
            return;
        }
    }
    queue_state(state, next_state, next_message);
}

/// Queue and publish regardless of the last state (the TS
/// `publishState(true)`: session starts always report).
fn publish_force(state: &mut ReporterState) {
    let (next_state, next_message) = desired_state(state);
    queue_state(state, next_state, next_message);
}

fn queue_state(state: &mut ReporterState, next_state: PaneState, next_message: Option<String>) {
    // The slot only QUEUES here: `last_state` marks what is on the
    // wire, recorded after a successful send — a state whose send
    // failed (Herdr down) stays UNpublished, so the same state is
    // re-sent at the next boundary instead of being deduped away.
    state.pending = Some(PendingReport {
        state: next_state,
        message: next_message,
    });
}
