use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;

pub(crate) const CTRL_C_WINDOW_MS: u64 = 2_000;
const CTRL_C: &str = "ctrl+c";
pub(crate) const FORCE_QUIT_AFTER_MS: u64 = 1_500;
const EXIT_PROGRESS_GRACE_MS: u64 = 500;
const WATCHDOG_POLL_MS: u64 = 25;
const WATCHDOG_THREAD_NAME: &str = "tui-exit-watchdog";

static LAST_EXIT_PROGRESS: Mutex<Option<Instant>> = Mutex::new(None);

pub fn note_exit_progress() {
    if let Ok(mut last) = LAST_EXIT_PROGRESS.lock() {
        *last = Some(Instant::now());
    }
}

fn force_quit_due(now: Instant, deadline: Instant, last_progress: Option<Instant>) -> bool {
    now >= deadline
        && !last_progress.is_some_and(|last| {
            now.duration_since(last) <= Duration::from_millis(EXIT_PROGRESS_GRACE_MS)
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtrlCDecision {
    Record,
    ArmForceQuit,
}

fn classify_pair(prev_ms: u64, now_ms: u64) -> CtrlCDecision {
    if prev_ms == 0 || now_ms.saturating_sub(prev_ms) > CTRL_C_WINDOW_MS {
        CtrlCDecision::Record
    } else {
        CtrlCDecision::ArmForceQuit
    }
}

struct GuardState {
    base: Instant,
    force_deadline_ms: AtomicU64,
    last_ctrl_c_ms: AtomicU64,
    observed_ctrl_c: AtomicU64,
    handled_ctrl_c: AtomicU64,
    settled: AtomicBool,
    watchdog_spawned: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct ExitGuard {
    state: Arc<GuardState>,
}

impl Default for ExitGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl ExitGuard {
    pub(crate) fn new() -> Self {
        ExitGuard {
            state: Arc::new(GuardState {
                base: Instant::now(),
                force_deadline_ms: AtomicU64::new(u64::MAX),
                last_ctrl_c_ms: AtomicU64::new(0),
                observed_ctrl_c: AtomicU64::new(0),
                handled_ctrl_c: AtomicU64::new(0),
                settled: AtomicBool::new(false),
                watchdog_spawned: AtomicBool::new(false),
            }),
        }
    }

    fn ms(&self, at: Instant) -> u64 {
        at.checked_duration_since(self.state.base)
            .map_or(1, |elapsed| elapsed.as_millis() as u64 + 1)
    }

    pub(crate) fn observe_key(&self, key: &KeyEvent) {
        if crate::keys::key_event_to_id(key).as_deref() != Some(CTRL_C) {
            return;
        }
        self.state.observed_ctrl_c.fetch_add(1, Ordering::SeqCst);
        let now_ms = self.ms(Instant::now());
        let prev_ms = self.state.last_ctrl_c_ms.swap(now_ms, Ordering::SeqCst);
        if classify_pair(prev_ms, now_ms) == CtrlCDecision::ArmForceQuit {
            self.arm(now_ms + FORCE_QUIT_AFTER_MS);
        }
    }

    pub(crate) fn note_key_handled(&self, id: &str) {
        if id != CTRL_C {
            return;
        }
        let handled = self.state.handled_ctrl_c.fetch_add(1, Ordering::SeqCst) + 1;
        if handled >= self.state.observed_ctrl_c.load(Ordering::SeqCst) {
            self.disarm();
        }
    }

    pub(crate) fn arm_for_exit(&self) {
        let now_ms = self.ms(Instant::now());
        self.arm(now_ms + FORCE_QUIT_AFTER_MS);
    }

    fn arm(&self, deadline_ms: u64) {
        let mut current = self.state.force_deadline_ms.load(Ordering::SeqCst);
        while deadline_ms < current {
            match self.state.force_deadline_ms.compare_exchange(
                current,
                deadline_ms,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        if !self.state.watchdog_spawned.swap(true, Ordering::SeqCst) {
            spawn_watchdog(&Arc::clone(&self.state));
        }
    }

    fn disarm(&self) {
        self.state
            .force_deadline_ms
            .store(u64::MAX, Ordering::SeqCst);
    }

    pub(crate) fn cancel(&self) {
        self.state.settled.store(true, Ordering::SeqCst);
        self.disarm();
    }
}

fn spawn_watchdog(state: &Arc<GuardState>) {
    let thread_state = Arc::clone(state);
    let spawned = std::thread::Builder::new()
        .name(WATCHDOG_THREAD_NAME.to_string())
        .spawn(move || loop {
            if thread_state.settled.load(Ordering::Acquire) {
                return;
            }
            let deadline_ms = thread_state.force_deadline_ms.load(Ordering::SeqCst);
            if deadline_ms == u64::MAX {
                std::thread::sleep(Duration::from_millis(WATCHDOG_POLL_MS));
                continue;
            }
            let deadline = thread_state.base + Duration::from_millis(deadline_ms);
            let now = Instant::now();
            if now >= deadline {
                let last_progress = LAST_EXIT_PROGRESS.lock().ok().and_then(|last| *last);
                if force_quit_due(now, deadline, last_progress) {
                    force_quit();
                }
                std::thread::sleep(Duration::from_millis(WATCHDOG_POLL_MS));
                continue;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(WATCHDOG_POLL_MS)));
        });
    if spawned.is_err() {
        state.watchdog_spawned.store(false, Ordering::SeqCst);
    }
}

fn force_quit() -> ! {
    crate::exit_restore::restore_terminal();
    eprintln!("Prime Agent: shutdown stalled; forced exit.");
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

    static PROGRESS_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    #[test]
    fn force_quit_holds_only_while_progress_is_fresh() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        assert!(!force_quit_due(now, deadline, None));
        assert!(!force_quit_due(now, deadline, Some(now)));
        assert!(force_quit_due(deadline, deadline, None));
        let fresh = deadline
            .checked_sub(Duration::from_millis(EXIT_PROGRESS_GRACE_MS))
            .expect("the grace window precedes the deadline");
        assert!(!force_quit_due(deadline, deadline, Some(fresh)));
        let stale = deadline
            .checked_sub(Duration::from_millis(EXIT_PROGRESS_GRACE_MS + 1))
            .expect("the stale timestamp precedes the deadline");
        assert!(force_quit_due(deadline, deadline, Some(stale)));
    }

    #[test]
    fn note_exit_progress_stamps_the_last_observation() {
        let _state = PROGRESS_STATE_LOCK.lock();
        {
            let mut last = LAST_EXIT_PROGRESS.lock().expect("progress lock");
            *last = None;
        }
        note_exit_progress();
        let first = LAST_EXIT_PROGRESS
            .lock()
            .expect("progress lock")
            .expect("the note stamped an observation");
        note_exit_progress();
        let second = LAST_EXIT_PROGRESS
            .lock()
            .expect("progress lock")
            .expect("the note stamped again");
        assert!(second >= first, "the stamp keeps the LAST observation");
    }

    #[test]
    fn first_press_records_and_pairs_arm() {
        assert_eq!(classify_pair(0, 500), CtrlCDecision::Record);
        assert_eq!(classify_pair(500, 2_200), CtrlCDecision::ArmForceQuit);
        assert_eq!(
            classify_pair(500, 500 + CTRL_C_WINDOW_MS),
            CtrlCDecision::ArmForceQuit
        );
        assert_eq!(
            classify_pair(500, 501 + CTRL_C_WINDOW_MS),
            CtrlCDecision::Record
        );
    }

    #[test]
    fn non_ctrl_c_keys_never_count() {
        let guard = ExitGuard::new();
        let plain_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        guard.observe_key(&plain_c);
        assert_eq!(guard.state.last_ctrl_c_ms.load(Ordering::SeqCst), 0);
        let mut release = ctrl_c();
        release.kind = KeyEventKind::Release;
        guard.observe_key(&release);
        assert_eq!(guard.state.last_ctrl_c_ms.load(Ordering::SeqCst), 0);
        assert_eq!(guard.state.observed_ctrl_c.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn single_press_never_arms_and_pairs_arm_at_the_second_press() {
        let guard = ExitGuard::new();
        guard.observe_key(&ctrl_c());
        let first = guard.state.last_ctrl_c_ms.load(Ordering::SeqCst);
        assert!(first > 0);
        assert_eq!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX,
            "a single press never arms the force quit"
        );
        guard.observe_key(&ctrl_c());
        let second = guard.state.last_ctrl_c_ms.load(Ordering::SeqCst);
        assert!(second >= first);
        let deadline = guard.state.force_deadline_ms.load(Ordering::SeqCst);
        assert!(
            deadline >= second + FORCE_QUIT_AFTER_MS,
            "the pair arms the force deadline at the second press"
        );
        guard.cancel();
    }

    #[test]
    fn handling_every_observed_press_without_exiting_disarms() {
        let guard = ExitGuard::new();
        guard.observe_key(&ctrl_c());
        guard.observe_key(&ctrl_c());
        assert_ne!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
        guard.note_key_handled(CTRL_C);
        assert_ne!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX,
            "a handled press never clears the deadline of a queued one"
        );
        guard.note_key_handled(CTRL_C);
        assert_eq!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
        guard.cancel();
    }

    #[test]
    fn a_new_pair_re_arms_after_a_consumed_one() {
        let guard = ExitGuard::new();
        guard.observe_key(&ctrl_c());
        guard.note_key_handled(CTRL_C);
        assert_eq!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
        std::thread::sleep(Duration::from_millis(CTRL_C_WINDOW_MS + 10));
        guard.observe_key(&ctrl_c());
        assert_eq!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
        guard.observe_key(&ctrl_c());
        assert_ne!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
        guard.cancel();
    }

    #[test]
    fn arming_keeps_the_earliest_deadline() {
        let guard = ExitGuard::new();
        guard.arm(10_000);
        guard.arm(5_000);
        assert_eq!(guard.state.force_deadline_ms.load(Ordering::SeqCst), 5_000);
        guard.arm(9_000);
        assert_eq!(guard.state.force_deadline_ms.load(Ordering::SeqCst), 5_000);
        guard.cancel();
    }

    #[test]
    fn arm_for_exit_arms_from_now() {
        let guard = ExitGuard::new();
        let before = guard.ms(Instant::now());
        guard.arm_for_exit();
        let after = guard.ms(Instant::now());
        let deadline = guard.state.force_deadline_ms.load(Ordering::SeqCst);
        assert!(before + FORCE_QUIT_AFTER_MS <= deadline);
        assert!(deadline <= after + FORCE_QUIT_AFTER_MS);
        guard.cancel();
    }

    #[test]
    fn cancel_settles_and_disarms() {
        let guard = ExitGuard::new();
        guard.observe_key(&ctrl_c());
        guard.observe_key(&ctrl_c());
        guard.cancel();
        assert!(guard.state.settled.load(Ordering::Acquire));
        assert_eq!(
            guard.state.force_deadline_ms.load(Ordering::SeqCst),
            u64::MAX
        );
    }
}
