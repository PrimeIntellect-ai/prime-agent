//! The daemon's agent-inbox seams: the settings gate (`agentInbox.*`), the
//! engine's per-session store slot the worker's notice sink and reminder
//! read, and the periodic unread-reminder task. The store itself, its
//! journal, and the `rlm.inbox.*` host requests live in pa-core
//! (`session_engine::inbox`).

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use pa_core::session_engine::inbox::SessionInbox;

use crate::agent_engine::AgentSessionEngine;
use crate::journal::WorkerRecoveryJournal;
use crate::worker::SessionCore;

/// The poll period while the reminder is disabled (`reminderIntervalMs`
/// of `0`): a later settings flip still arms it.
const INBOX_REMINDER_DISABLED_POLL_MS: u64 = 60_000;

impl AgentSessionEngine {
    /// The current session's inbox store, set at every session build.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn set_inbox(&self, inbox: Arc<SessionInbox>) {
        *self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbox);
    }

    /// Drop the current session's inbox store (the retire seam: a
    /// retired session's store never serves a replacement's rebuild).
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn clear_inbox(&self) {
        *self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Install the worker's post-drain seam for the inbox (the wake-row
    /// refresh): every session build copies it onto the freshly opened
    /// store, and the kernel's read handler runs it after each drain.
    ///
    /// # Panics
    ///
    /// Panics when the read-hook slot lock is poisoned.
    pub(crate) fn set_inbox_read_hook(&self, hook: pa_core::session_engine::inbox::InboxReadHook) {
        *self
            .inbox_read_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// The installed post-drain seam, when the worker set one.
    ///
    /// # Panics
    ///
    /// Panics when the read-hook slot lock is poisoned.
    pub(crate) fn inbox_read_hook(&self) -> Option<pa_core::session_engine::inbox::InboxReadHook> {
        self.inbox_read_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The current session's inbox store, when a session is built.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn inbox(&self) -> Option<Arc<SessionInbox>> {
        self.inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether the given store is still the session's published inbox: the
    /// reminder cycle (and any read-and-queue admission) verifies its
    /// captured store under the slot's own mutex, so a replacement that
    /// installed the next session's store never admits over the retired
    /// one's count.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn is_live_inbox(&self, inbox: &Arc<SessionInbox>) -> bool {
        self.inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, inbox))
    }

    /// The identity-checked durable push: the slot identity is re-checked
    /// and the notice appended under the SLOT's own mutex (the same lock the
    /// retire's [`Self::clear_inbox`] takes), so a concurrent retire — or a
    /// `create` replacement that installs the next session's store — either
    /// waits for this append (the replacement's build can only open the
    /// journal after the clear, with the record already on disk) or lands
    /// first and this call answers `None` (the sender retries into the
    /// replacement store). A retired store never takes an append that could
    /// race the next build's reopen and compaction of the same journal, and
    /// a delivery can never succeed against a store the replacement cannot
    /// read.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn push_to_live_inbox(
        &self,
        inbox: &Arc<SessionInbox>,
        notice: pa_core::session_engine::inbox::InboxNotice,
        at_ms: u64,
    ) -> Option<pa_core::session_engine::inbox::InboxMessage> {
        let slot = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, inbox))
        {
            return None;
        }
        Some(inbox.push(notice, at_ms))
    }

    /// The identity-checked withdrawal of a heartbeat job's waiting
    /// fires, under the slot's mutex like [`Self::push_to_live_inbox`]:
    /// a retired store never journals a withdrawal that could race the
    /// replacement's reopen of the same journal. `None` when the store
    /// is no longer the session's published inbox.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn withdraw_heartbeat_from_live_inbox(
        &self,
        inbox: &Arc<SessionInbox>,
        job_id: &str,
    ) -> Option<Vec<pa_core::session_engine::inbox::InboxMessage>> {
        let slot = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, inbox))
        {
            return None;
        }
        Some(inbox.withdraw_heartbeat(job_id))
    }
}

impl AgentSessionEngine {
    /// Current count of active (unsettled) child subagents for this session.
    pub(crate) fn active_agent_count(&self) -> usize {
        self.children
            .as_ref()
            .map_or(0, |children| children.active_child_count())
    }

    /// Session artifact directory where overflow files for long inline notices
    /// are saved (beside `inbox.jsonl`).
    pub(crate) fn inline_notice_spill_dir(&self) -> Option<std::path::PathBuf> {
        self.inbox()
            .and_then(|inbox| inbox.journal_dir().map(Path::to_path_buf))
    }
}

/// `agentInbox.enabled` (default on): the kill switch that restores
/// direct inline notice-row steering.
pub(crate) fn inbox_enabled(cwd: &Path, agent_dir: &Path) -> bool {
    pa_core::settings::SettingsManager::create(cwd, agent_dir).get_agent_inbox_enabled()
}

/// `agentInbox.reminderIntervalMs` (default 10 minutes, `0` disables).
pub(crate) fn reminder_interval_ms(cwd: &Path, agent_dir: &Path) -> u64 {
    pa_core::settings::SettingsManager::create(cwd, agent_dir)
        .get_agent_inbox_reminder_interval_ms()
}

/// Resolve the frequency-based inbox routing configuration from settings.
pub(crate) fn routing_config(
    cwd: &Path,
    agent_dir: &Path,
) -> pa_core::session_engine::inbox::InboxRoutingConfig {
    let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
    pa_core::session_engine::inbox::InboxRoutingConfig {
        enabled: settings.get_agent_inbox_enabled(),
        mode: settings.get_agent_inbox_mode(),
        swarm_agent_threshold: settings.get_agent_inbox_swarm_agent_threshold(),
        burst_threshold: settings.get_agent_inbox_burst_threshold(),
        burst_window_ms: settings.get_agent_inbox_burst_window_ms(),
        inline_max_chars: settings.get_agent_inbox_inline_max_chars(),
    }
}

/// Whether incoming notices for `engine` route through the held, coalescing
/// `SessionInbox` store (`Auto` and `Pull` modes when `agentInbox.enabled` is
/// true) vs direct lane delivery (explicit `mode: "inline"` or the kill switch
/// `agentInbox.enabled: false`).
pub(crate) fn should_use_inbox_store(
    engine: &AgentSessionEngine,
    agent_dir: &Path,
) -> (bool, pa_core::session_engine::inbox::InboxRoutingConfig) {
    let config = routing_config(&engine.cwd(), agent_dir);
    let use_store = config.enabled && config.mode != pa_core::settings::AgentInboxMode::Inline;
    (use_store, config)
}

/// Record one inbox arrival in `engine.inbox_router` and report whether the
/// queued wake row may inline 1-2 items (`true` in quiet `Auto` mode; `false`
/// under explicit `Pull`, swarms `>= swarmAgentThreshold`, or bursts).
pub(crate) fn record_arrival_allow_inline(engine: &AgentSessionEngine) -> bool {
    let config = routing_config(&engine.cwd(), &engine.config.agent_dir);
    let now_ms = pa_core::autonomous::now_millis();
    engine
        .inbox_router
        .record_arrival(now_ms, config.burst_window_ms);
    engine
        .inbox_router
        .allow_inline(now_ms, engine.active_agent_count(), &config)
}

/// Read-only check at wake-row delivery: whether the delivered wake row may
/// inline 1-2 items and auto-mark them read, or must stay summary-only for
/// `rlm.inbox.read()`.
pub(crate) fn allow_inline_delivery(engine: &AgentSessionEngine) -> bool {
    let config = routing_config(&engine.cwd(), &engine.config.agent_dir);
    let now_ms = pa_core::autonomous::now_millis();
    engine
        .inbox_router
        .allow_inline(now_ms, engine.active_agent_count(), &config)
}

/// Build an inline lookup hint for a bash completion row (handle pid).
pub(crate) fn bash_lookup_hint(details: Option<&serde_json::Value>) -> Option<String> {
    let pid = details?.get("pid").and_then(serde_json::Value::as_u64)?;
    Some(format!("inspect handle via handle.output() (pid:{pid})"))
}

/// The periodic unread reminder: while the session's inbox stays
/// non-empty, one steering row repeats the waiting count every
/// `reminderIntervalMs`; the interval re-reads each cycle — including
/// after the wait, so a flip to `0` never admits — and an empty inbox,
/// a `0` interval, a closed session, or `agentInbox.enabled: false`
/// skips the cycle (the period resets when it drains; a closed session
/// keeps polling so a later session on the worker re-arms the loop).
pub(crate) fn spawn_inbox_reminder(
    engine: Weak<AgentSessionEngine>,
    core: &Arc<Mutex<SessionCore>>,
    work_notify: &Arc<crate::worker::WorkNotify>,
    recovery: &Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    agent_dir: &std::path::Path,
) {
    let core = Arc::clone(core);
    let work_notify = Arc::clone(work_notify);
    let recovery = Arc::clone(recovery);
    let agent_dir = agent_dir.to_path_buf();
    tokio::spawn(async move {
        loop {
            let interval_ms = match engine.upgrade() {
                Some(engine) => reminder_interval_ms(&engine.cwd(), &agent_dir),
                None => return,
            };
            let wait_ms = if interval_ms == 0 {
                INBOX_REMINDER_DISABLED_POLL_MS
            } else {
                interval_ms
            };
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            // `0` disables the reminder: this cycle admits nothing; the
            // poll re-reads the interval next cycle, so a later settings
            // flip re-arms it.
            if interval_ms == 0 {
                continue;
            }
            let Some(engine) = engine.upgrade() else {
                return;
            };
            // The interval re-reads after the wait too: a flip to `0`
            // while this cycle slept never admits (the sample above only
            // chose the wait).
            if reminder_interval_ms(&engine.cwd(), &agent_dir) == 0 {
                continue;
            }
            // A closed session skips the cycle instead of ending the
            // loop: the worker outlives its sessions, so a later session
            // on the same worker must re-arm the reminder.
            if engine.session_is_closed() {
                continue;
            }
            let Some(inbox) = engine.inbox() else {
                continue;
            };
            // The kill switch re-reads each cycle: `agentInbox.enabled:
            // false` never wakes the agent (the notice sink applies the
            // same setting per notice).
            if !inbox_enabled(&engine.cwd(), &agent_dir) {
                continue;
            }
            let closed = {
                let engine = std::sync::Arc::clone(&engine);
                move || engine.session_is_closed()
            };
            crate::worker::admit_inbox_reminder(
                &recovery,
                &core,
                &work_notify,
                &inbox,
                closed,
                Some(engine.as_ref()),
            );
        }
    });
}
