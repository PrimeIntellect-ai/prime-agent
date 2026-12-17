//! The daemon's agent-inbox routing: the settings gate (`agentInbox.*`),
//! the engine's per-session store slot, the [`InboxRouter`] every notice
//! source goes through, and the periodic unread-reminder task. The store
//! itself, its journal, and the `rlm.inbox.*` host requests live in
//! pa-core (`session_engine::inbox`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use pa_core::session_engine::inbox::{InboxNotice, SessionInbox};
use pa_types::inbox_notice::{INBOX_CLASS_AGENT_MESSAGE, INBOX_CLASS_HEARTBEAT};

use crate::agent_engine::AgentSessionEngine;
use crate::journal::WorkerRecoveryJournal;
use crate::worker::{
    admit_inbox_reminder, announce_waiting_inbox, checkpoint_queue_recovery,
    clear_withdrawn_progress_note, refresh_inbox_wake_rows, store_and_announce, wake_delay,
    EventPump, Lane, QueueCheckpoint, SessionCore,
};

/// The poll period while the reminder is disabled (`reminderIntervalMs`
/// of `0`): a later settings flip still arms it.
const INBOX_REMINDER_DISABLED_POLL_MS: u64 = 60_000;

impl AgentSessionEngine {
    /// The inbox store for the current session file, opened and
    /// published unless the store already opened for the same session dir
    /// is published (kept even when its journal could not be read). Runs
    /// when a session opens (create, replacement), so notices route into
    /// the inbox before the first build.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn open_inbox(&self) -> Arc<SessionInbox> {
        let mut slot = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session_file = self.current_session_file();
        self.publish_inbox(&mut slot, session_file.as_deref())
    }

    /// The store a session build hands the kernel: the published store
    /// while the session is closed (a replacement points it at the new
    /// session before the session file moves), else the current session
    /// file's. The closed check and the file read run under the slot's
    /// lock, and a replacement marks the session closed before it swaps the
    /// slot, so a build never reopens the outgoing journal over the new
    /// session's store.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn build_inbox(&self) -> Arc<SessionInbox> {
        let mut slot = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, open)) = slot.as_ref().filter(|_| self.session_is_closed()) {
            return Arc::clone(open);
        }
        // Read under the slot's lock too: a replacement moves the file and
        // reopens the slot before it clears the closed marker.
        let session_file = self.current_session_file();
        self.publish_inbox(&mut slot, session_file.as_deref())
    }

    /// The replacement successor's store (`None`: an in-memory session),
    /// published like [`Self::open_inbox`]'s, except that a pathless
    /// successor always gets a fresh store: two pathless sessions have no
    /// session dir that tells them apart, and the outgoing session's
    /// notices stay with it.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn open_successor_inbox(&self, successor: Option<&Path>) -> Arc<SessionInbox> {
        let mut slot = self
            .inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if successor.is_none() {
            *slot = None;
        }
        self.publish_inbox(&mut slot, successor)
    }

    fn current_session_file(&self) -> Option<std::path::PathBuf> {
        self.session_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn publish_inbox(
        &self,
        slot: &mut Option<(Option<std::path::PathBuf>, Arc<SessionInbox>)>,
        session_file: Option<&Path>,
    ) -> Arc<SessionInbox> {
        let dir = session_file
            .and_then(pa_core::session_engine::harness_digest::session_artifact_dir_for_log);
        if let Some((_, open)) = slot.as_ref().filter(|(open_dir, _)| *open_dir == dir) {
            return Arc::clone(open);
        }
        let inbox = Arc::new(SessionInbox::open(dir.as_deref()));
        if let Some(hook) = self.inbox_read_hook() {
            inbox.set_read_hook(hook);
        }
        *slot = Some((dir, Arc::clone(&inbox)));
        inbox
    }

    /// Install the worker's post-drain seam for the inbox (the wake-row
    /// refresh): every opened store gets it, and the kernel's read
    /// handler runs it after each drain.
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

    /// The current session's inbox store, once a session opened.
    ///
    /// # Panics
    ///
    /// Panics when the inbox slot lock is poisoned.
    pub(crate) fn inbox(&self) -> Option<Arc<SessionInbox>> {
        self.inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(_, inbox)| Arc::clone(inbox))
    }
}

/// The one place that decides, for every machine notice (bash and
/// factory notices, agent messages, child exits, heartbeat fires),
/// whether it lands in the session's inbox or is delivered directly, and
/// that keeps the inbox wake rows in step with the store.
///
/// Every inbox step runs inside one `SessionCore` critical section with
/// the store looked up under it. A session's store is only swapped while
/// the session is closed, and a closed session's notice is stored without
/// a wake row, so a row never announces another session's store.
#[derive(Clone)]
pub(crate) struct InboxRouter {
    engine: Weak<AgentSessionEngine>,
    core: Arc<Mutex<SessionCore>>,
    recovery: Arc<Mutex<Option<WorkerRecoveryJournal>>>,
    work_notify: Arc<crate::worker::WorkNotify>,
    events: Arc<EventPump>,
    agent_dir: PathBuf,
}

impl InboxRouter {
    pub(crate) fn new(
        engine: &Arc<AgentSessionEngine>,
        core: &Arc<Mutex<SessionCore>>,
        recovery: &Arc<Mutex<Option<WorkerRecoveryJournal>>>,
        work_notify: &Arc<crate::worker::WorkNotify>,
        events: &Arc<EventPump>,
        agent_dir: &Path,
    ) -> Self {
        Self {
            engine: Arc::downgrade(engine),
            core: Arc::clone(core),
            recovery: Arc::clone(recovery),
            work_notify: Arc::clone(work_notify),
            events: Arc::clone(events),
            agent_dir: agent_dir.to_path_buf(),
        }
    }

    /// The engine while notices route to the inbox (`agentInbox.enabled`).
    fn routing_engine(&self) -> Option<Arc<AgentSessionEngine>> {
        let engine = self.engine.upgrade()?;
        inbox_enabled(&engine.cwd(), &self.agent_dir).then_some(engine)
    }

    /// Route one notice into the inbox: it is stored, and the queued
    /// arrival row announces it (a closing session only stores it; the
    /// next session open announces it). Returns whether the announcement
    /// waits behind a running turn, the inbox quota's refusal, or `None`
    /// when the caller delivers the notice directly (`agentInbox.enabled`
    /// is off).
    pub(crate) fn route(&self, notice: InboxNotice, lane: Lane) -> Option<Result<bool, String>> {
        let engine = self.routing_engine()?;
        self.route_notice(&engine, notice, lane, true)
    }

    /// [`Self::route`], except a closing session refuses the notice
    /// (`None`): during a replacement the published store is already the
    /// successor's, and the caller's direct lane row keeps the notice with
    /// the outgoing session.
    pub(crate) fn route_unless_closed(
        &self,
        notice: InboxNotice,
        lane: Lane,
    ) -> Option<Result<bool, String>> {
        let engine = self.routing_engine()?;
        self.route_notice(&engine, notice, lane, false)
    }

    /// [`Self::route`] whatever `agentInbox.enabled` says: an agent
    /// message past the direct lanes' pending cap spills into the inbox.
    pub(crate) fn spill(&self, notice: InboxNotice, lane: Lane) -> Option<Result<bool, String>> {
        let engine = self.engine.upgrade()?;
        self.route_notice(&engine, notice, lane, true)
    }

    fn route_notice(
        &self,
        engine: &AgentSessionEngine,
        notice: InboxNotice,
        lane: Lane,
        closed_stores: bool,
    ) -> Option<Result<bool, String>> {
        // Read before the lock: the settings lookup touches the disk.
        let wake_delay = wake_delay(&notice, Some(engine));
        self.admit_arrival(engine, |core, inbox, closed, allow_inline| {
            if closed && !closed_stores {
                return (None, false);
            }
            let routed =
                store_and_announce(core, inbox, closed, notice, lane, wake_delay, allow_inline);
            let admitted = routed.is_ok();
            (Some(routed), admitted)
        })
        .flatten()
    }

    /// [`Self::admission`] for one routed arrival: the arrival is recorded
    /// with the session's frequency router only once notices route to the
    /// inbox, and `f` also gets whether its wake row may inline items
    /// ([`record_arrival_allow_inline`]). Recorded before the core lock:
    /// the settings lookup touches the disk.
    pub(crate) fn arrival_admission<R>(
        &self,
        f: impl FnOnce(&mut SessionCore, &SessionInbox, bool, bool) -> (R, bool),
    ) -> Option<R> {
        let engine = self.routing_engine()?;
        self.admit_arrival(&engine, f)
    }

    fn admit_arrival<R>(
        &self,
        engine: &AgentSessionEngine,
        f: impl FnOnce(&mut SessionCore, &SessionInbox, bool, bool) -> (R, bool),
    ) -> Option<R> {
        let allow_inline = record_arrival_allow_inline(engine);
        self.admit(engine, |core, inbox, closed| {
            f(core, inbox, closed, allow_inline)
        })
    }

    /// Store one notice in the session's inbox without announcing it: an
    /// orphaned worker (its supervisor is lost) starts no turn, and the
    /// session's next open announces what waits. Runs whatever
    /// `agentInbox.enabled` says and past the inbox quota (the notice is
    /// the worker's own kernel work, never external fan-in), so it is
    /// never dropped.
    pub(crate) fn store_unannounced(&self, notice: InboxNotice) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        let _core = self.core.lock().unwrap();
        // Checked under the core lock: a replacement that closed the
        // session since the sink's check has published the successor's
        // store.
        if engine.session_is_closed() {
            return;
        }
        if let Some(inbox) = engine.inbox() {
            inbox.push(notice, pa_core::autonomous::now_millis());
        }
    }

    /// Run one inbox admission: `f` gets the locked core, the session's
    /// store, and whether the session is closing, and answers its result
    /// and whether it queued or changed a row (which checkpoints the
    /// queue and wakes the turn runner on an open session). `None` when
    /// notices do not route to the inbox (`agentInbox.enabled` off, no
    /// session open).
    pub(crate) fn admission<R>(
        &self,
        f: impl FnOnce(&mut SessionCore, &SessionInbox, bool) -> (R, bool),
    ) -> Option<R> {
        let engine = self.routing_engine()?;
        self.admit(&engine, f)
    }

    fn admit<R>(
        &self,
        engine: &AgentSessionEngine,
        f: impl FnOnce(&mut SessionCore, &SessionInbox, bool) -> (R, bool),
    ) -> Option<R> {
        let (result, admitted, closed) = {
            let mut core = self.core.lock().unwrap();
            let inbox = engine.inbox()?;
            let closed = engine.session_is_closed();
            let (result, admitted) = f(&mut core, &inbox, closed);
            (result, admitted, closed)
        };
        if admitted && !closed {
            self.publish(QueueCheckpoint::Admitted {
                operation: "steer_queued",
            });
        }
        Some(result)
    }

    /// Remove messages from the store and refresh the wake rows over what
    /// is left: `remove` runs inside the core critical section and
    /// answers whether it removed anything. Runs whatever
    /// `agentInbox.enabled` says, so rows queued before a flip still
    /// follow the store.
    pub(crate) fn withdraw(&self, remove: impl FnOnce(&mut SessionCore, &SessionInbox) -> bool) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        let changed = {
            let mut core = self.core.lock().unwrap();
            let Some(inbox) = engine.inbox() else {
                return;
            };
            let changed = remove(&mut core, &inbox) && refresh_inbox_wake_rows(&mut core, &inbox);
            // The idle-session progress note clears only once the lanes it
            // reported on are final.
            clear_withdrawn_progress_note(&core, engine.as_ref());
            changed
        };
        if changed {
            self.publish(QueueCheckpoint::Settle {
                operation: "queue_mutated",
            });
        }
    }

    /// The post-read refresh: `rlm.inbox.read` drained messages, so the
    /// wake rows that promised them retract or re-render.
    pub(crate) fn refresh_after_read(&self) {
        self.withdraw(|_, _| true);
    }

    /// Announce the messages already waiting when a session opens (a
    /// wake, a resume, a replacement): one arrival row covers every
    /// waiting message no queued row announces yet. The open re-reads the
    /// routing settings without recording an arrival, so the row and its
    /// delivery honor `agentInbox.mode` before the first new arrival.
    pub(crate) fn announce_waiting(&self) {
        let Some(engine) = self.routing_engine() else {
            return;
        };
        refresh_routing(&engine);
        let allow_inline = allow_inline_delivery(&engine);
        self.admit(&engine, |core, inbox, _| {
            ((), announce_waiting_inbox(core, inbox, allow_inline))
        });
    }

    /// One reminder cycle: queue the unread reminder while the session is
    /// open and its inbox holds messages.
    pub(crate) fn remind(&self) {
        self.admission(|core, inbox, closed| ((), !closed && admit_inbox_reminder(core, inbox)));
    }

    /// The queue checkpoint, the turn runner's wake, and the queue strip
    /// refresh after a row changed.
    fn publish(&self, checkpoint: QueueCheckpoint) {
        checkpoint_queue_recovery(&self.recovery, &self.core, checkpoint);
        self.work_notify.notify_one();
        let _ = crate::worker::emit_action_update_fresh(&self.core, &self.events);
    }
}

/// Move the waiting agent messages and heartbeat fires from the outgoing
/// session's inbox into the successor's (a new session or a fork continues
/// the conversation, and the session's scheduled jobs rebind onto it, so a
/// fire follows its job and the job's pause or delete withdraws it). Bash,
/// child, and factory notices stay with their session: they are about that
/// session's own work. The successor's
/// copies are written first and the outgoing records removed after (only
/// once the copies are durable), so a crash leaves a message in both
/// inboxes, never in neither. Each copy keeps its arrival time and carries
/// `meta.movedFrom` (`<session id>/<inbox id>`), so a repeated move after
/// such a crash never adds a second copy.
pub(crate) fn move_waiting_messages(from: &SessionInbox, to: &SessionInbox, from_session: &str) {
    let already_moved: Vec<String> = to
        .waiting_messages()
        .into_iter()
        .filter_map(|message| {
            message
                .meta
                .get("movedFrom")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut moved = std::collections::BTreeSet::new();
    for (class, message) in from.waiting_messages().into_iter().filter_map(|message| {
        let class = [INBOX_CLASS_AGENT_MESSAGE, INBOX_CLASS_HEARTBEAT]
            .into_iter()
            .find(|class| *class == message.class)?;
        Some((class, message))
    }) {
        let origin = format!("{from_session}/{}", message.id);
        if !already_moved.contains(&origin) {
            let mut meta = message.meta;
            if !meta.is_object() {
                meta = serde_json::json!({});
            }
            meta["movedFrom"] = serde_json::json!(origin);
            to.push(
                InboxNotice {
                    class,
                    sender: message.sender,
                    text: message.text,
                    meta,
                },
                message.arrived_at_ms,
            );
        }
        moved.insert(message.id);
    }
    // A memory-only successor (its journal write failed) keeps the
    // outgoing records: a crash must not lose what it cannot persist.
    if to.persistence_error().is_none() {
        from.withdraw_ids(&moved);
    }
}

impl AgentSessionEngine {
    /// Current count of active (unsettled) child subagents for this session.
    pub(crate) fn active_agent_count(&self) -> usize {
        self.children
            .as_ref()
            .map_or(0, |children| children.active_child_count())
    }
}

/// `agentInbox.enabled` (default on): the kill switch that restores
/// direct notice-row steering. Deliveries past the direct route's pending
/// cap still spill into the inbox.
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
    }
}

/// Record one inbox arrival in `engine.inbox_router` and report whether the
/// queued wake row may inline 1-2 items (`true` in quiet `Auto` mode; `false`
/// under explicit `Pull`, swarms `>= swarmAgentThreshold`, or bursts).
pub(crate) fn record_arrival_allow_inline(engine: &AgentSessionEngine) -> bool {
    let config = refresh_routing(engine);
    let now_ms = pa_core::autonomous::now_millis();
    engine
        .inbox_router
        .record_arrival(now_ms, config.burst_window_ms);
    engine
        .inbox_router
        .allow_inline(now_ms, engine.active_agent_count(), &config)
}

/// Re-read the session's routing settings into `engine.inbox_routing`.
fn refresh_routing(
    engine: &AgentSessionEngine,
) -> pa_core::session_engine::inbox::InboxRoutingConfig {
    let config = routing_config(&engine.cwd(), &engine.config.agent_dir);
    *engine.inbox_routing.lock().unwrap() = config;
    config
}

/// Read-only check at wake-row delivery: whether the delivered wake row may
/// inline 1-2 items and auto-mark them read, or must stay summary-only for
/// `rlm.inbox.read()`. Uses the routing settings the latest arrival or
/// session open read.
pub(crate) fn allow_inline_delivery(engine: &AgentSessionEngine) -> bool {
    let config = *engine.inbox_routing.lock().unwrap();
    let now_ms = pa_core::autonomous::now_millis();
    engine
        .inbox_router
        .allow_inline(now_ms, engine.active_agent_count(), &config)
}

/// The periodic unread reminder: while the session's inbox stays
/// non-empty, one steering row repeats the waiting count every
/// `reminderIntervalMs`. The interval re-reads each cycle (also after
/// the wait, so a flip to `0` never admits); a `0` interval, an empty
/// inbox, a closed session, or `agentInbox.enabled: false` skips the
/// cycle.
pub(crate) fn spawn_inbox_reminder(router: InboxRouter) {
    tokio::spawn(async move {
        loop {
            let interval_ms = match router.engine.upgrade() {
                Some(engine) => reminder_interval_ms(&engine.cwd(), &router.agent_dir),
                None => return,
            };
            let wait_ms = if interval_ms == 0 {
                INBOX_REMINDER_DISABLED_POLL_MS
            } else {
                interval_ms
            };
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            if interval_ms == 0 {
                continue;
            }
            let Some(engine) = router.engine.upgrade() else {
                return;
            };
            if reminder_interval_ms(&engine.cwd(), &router.agent_dir) == 0 {
                continue;
            }
            router.remind();
        }
    });
}
