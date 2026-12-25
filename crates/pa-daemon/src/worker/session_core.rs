//! The live session's state block.
use super::QueuedItem;

use std::collections::VecDeque;

use serde_json::Value;

use crate::session_store::SessionFile;
use crate::types::SessionActionSnapshot;

/// The live session: store, queue, sequencing; shared by the connection
/// tasks, the runner, and the compaction manager via the core mutex.
pub(crate) struct SessionCore {
    pub(crate) active_session_id: String,
    pub(crate) generation: String,
    pub(crate) last_event_sequence: u64,
    pub(crate) store: Option<SessionFile>,
    pub(crate) cwd: String,
    pub(crate) steering: VecDeque<QueuedItem>,
    pub(crate) follow_up: VecDeque<QueuedItem>,
    pub(crate) busy: bool,
    pub(crate) turn_started: bool,
    pub(crate) unaccepted_turn_tail: Option<(
        super::Lane,
        Vec<Option<crate::journal::WorkerQueueItemRecord>>,
    )>,
    pub(crate) created: bool,
    pub(crate) attached_client_ids: Vec<String>,
    pub(crate) abort_requested: bool,
    /// Explicit cancellation of this picked delivery; graceful shutdown is excluded.
    pub(crate) turn_cancelled: bool,
    /// A successful terminal Done was observed for this picked delivery.
    pub(crate) turn_completed: bool,
    /// The terminal error of the most recent delivery when it failed (`Done(Err)`).
    pub(crate) last_turn_error: Option<String>,
    pub(crate) last_user_refine_error: Option<String>,
    /// A flow that detaches from the interrupted turn's events (a manual
    /// `compact`, a branch navigation) swallowed the aborted row in TS, so the
    /// gate's aborted-row exception stays closed while it settles its turn.
    pub(crate) suppress_aborted_row: bool,
    pub(crate) shutdown_requested: bool,
    /// Set by the supervisor-lost monitor when it stops a backgrounded
    /// cell: no client watches the worker, so a kernel notice waits in the
    /// durable inbox instead of waking a turn.
    pub(crate) supervisor_lost: bool,
    /// True while a compaction run is in flight (TS `isCompacting`).
    pub(crate) compacting: bool,
    /// The turn's tool calls in flight, keyed by tool-call id: the
    /// roster summary derives `isRunningTools` from its size.
    pub(crate) running_tool_calls: std::collections::HashSet<String>,
    /// The session's tool executions so far (the summary's `toolUseCount`):
    /// bumped per `tool_execution_start` under the same core lock the frames
    /// sequence under, and seeded from the session file when a worker opens
    /// it, so a revived session never resets the count.
    pub(crate) tool_use_count: u64,
    /// Admission ids belonging to the current in-flight turn. The queue
    /// handoff and owned cancellation both inspect this under the core lock.
    pub(crate) running_admission_ids: std::collections::HashSet<String>,
    /// TS `autoCompactionEnabled` (settings default: on).
    pub(crate) auto_compaction_enabled: bool,
    /// The last broadcast queue snapshot (TS `_lastSessionActionSnapshot`):
    /// `session_action_update` fires only when the projection changed.
    pub(crate) last_action_snapshot: Option<SessionActionSnapshot>,
    /// This session's RLM recursion depth (children run at depth + 1).
    pub(crate) rlm_depth: u32,
    /// The wall-clock ms of this session's last activity: stamped every time
    /// the runner parks after work, so the idle-eviction clock measures from
    /// the true end of the last activity. Zero means "no activity yet".
    pub(crate) last_activity_ms: u64,
    /// `top-level` | `subagent` (summary `runtimeKind`).
    pub(crate) runtime_kind: String,
    /// The Decision API child flag (create `decisionChild`, worker launch
    /// env): summary `decisionChild`, so the agents view hides System 1
    /// children from the user while costs still roll up.
    pub(crate) decision_child: bool,
    /// The `--no-session` tree board path this session minted at create (an
    /// inherited `boardPath` is never recorded here): the session's close
    /// removes its directory.
    pub(crate) minted_board_path: Option<std::path::PathBuf>,
    /// The session's EXPLICIT delegation effort (create `subagentEffort`):
    /// summary `subagentEffort`, so a passivated child's row keeps what the
    /// saved-session wake replays into the revived create (absent = the
    /// settings default resolves at wake, never a pinned stale one).
    pub(crate) subagent_effort: Option<pa_types::ai::SubagentEffort>,
    /// The subagent runtime identity (create `runtimeMetadata`): the child id
    /// and the parent's ids, so the roster keys children `parentPath#childId`.
    pub(crate) rlm_child_id: Option<String>,
    pub(crate) parent_active_session_id: Option<String>,
    pub(crate) parent_session_id: Option<String>,
    /// The create command's harness `childScript` (kept across the runtime swap
    /// so a replacement's children stay scripted); `None` for product sessions.
    pub(crate) child_script: Option<String>,
    /// The session's service-tier preference (TS `_serviceTierPreference`,
    /// `None` = "auto"): clamps `priority` to `default` without fast mode.
    pub(crate) service_tier: Option<pa_types::ai::ServiceTier>,
    /// The ACTIVE tier the engine's request slot carries: the preference clamped
    /// to the current model. Diverges from `service_tier` only while the current
    /// model does not support the requested tier.
    pub(crate) active_service_tier: Option<pa_types::ai::ServiceTier>,
    /// The queue delivery modes: "all" or "one-at-a-time". The steering default
    /// is "all" (queued steers co-deliver as ONE turn); the follow-up default is
    /// "one-at-a-time" (drain one per turn when idle).
    pub(crate) steering_mode: String,
    pub(crate) follow_up_mode: String,
    /// The one-shot forced steering batch (armed by `abort_and_send_queued`):
    /// armed items co-deliver as ONE batched turn at the next boundary, even
    /// under "one-at-a-time". Disarms when no armed item remains queued.
    pub(crate) forced_all_steering: bool,
    /// A retry in flight was aborted (`abort_retry`); the turn's abort
    /// probe reads it and the next turn start clears it.
    pub(crate) retry_abort_requested: bool,
    /// Queued-input admission is suspended (`requestAbort` and manual `compact()`
    /// set it): the runner drains nothing and a plain prompt is rejected. Cleared
    /// by the resume sites: `steer`/`follow_up`, `streamingBehavior`, `resume_queue`,
    /// a queued-message mutation, a cron/heartbeat fire, a compact with an active goal.
    pub(crate) queued_input_suspended: bool,
    pub(crate) abort_suspended_queue: bool,
    /// Restored next-turn rows (TS `_pendingNextTurnMessages`,
    /// `restore_next_turn`): delivered as prefix rows with the next turn.
    pub(crate) pending_next_turn: Vec<Value>,
    /// The queue projection's active action: the runner sets the phase transitions
    /// (`preparing` at pickup, `committing` at the first row, `running` at the
    /// first assistant frame) and clears it once the turn settles.
    pub(crate) active_action: Option<crate::types::SessionActionActive>,
    /// The earliest instant the queued inbox arrival row may start a turn on
    /// an idle session (the success hold or the debounce, see
    /// `inbox_router::wake_delay`); cleared when the row delivers.
    pub(crate) inbox_wake_due: Option<tokio::time::Instant>,
    /// Whether the currently coalesced inbox arrival batch may still inline
    /// items at wake delivery (`false` once any arrival in the batch tripped
    /// burst/pull routing, so a long `successHoldMs` hold cannot lose burst
    /// routing when the shorter `burstWindowMs` ages out before delivery).
    pub(crate) inbox_batch_allow_inline: bool,
    /// The inbox items the picked arrival row shows: its accepted
    /// transcript row withdraws them, so a turn that never accepts the row
    /// leaves them waiting.
    pub(crate) inbox_shown_unaccepted: std::collections::BTreeSet<String>,
    /// The last run ended at a tool boundary with a steer queued: that steer
    /// cut it, so the row that cut it continues the turn at once.
    pub(crate) run_cut_at_tool_boundary: bool,
}

impl SessionCore {
    /// Whether a turn, compaction, or queued action is in flight (TS
    /// `hasOngoingSessionWork`); the supervisor-lost exit waits for it to settle.
    pub(crate) fn has_ongoing_work(&self) -> bool {
        self.busy || self.compacting || !self.steering.is_empty() || !self.follow_up.is_empty()
    }

    /// Whether the turn runner holds queued input instead of admitting it:
    /// an input pause, the queued-input suspension, or a manual compaction.
    pub(crate) fn queued_input_parked(
        &self,
        input_pauses: &crate::session_input_pause::InputPauseTable,
    ) -> bool {
        input_pauses.paused() || self.queued_input_suspended || self.compacting
    }

    /// The instant the turn runner waits for instead of taking queued work:
    /// `Some` only while the inbox arrival row is the only queued item (in
    /// either lane), its due time is still ahead, and the last run ended on
    /// its own. Any other
    /// queued work starts a turn the row joins, and a run cut at a tool
    /// boundary continues at once with the row that cut it.
    pub(crate) fn inbox_wake_hold(
        &self,
        now: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        let mut queued = self.steering.iter().chain(self.follow_up.iter());
        let only_the_arrival_row = matches!(
            (queued.next(), queued.next()),
            (Some(item), None) if item.queue_key.as_deref() == Some(super::INBOX_ARRIVAL_QUEUE_KEY)
        );
        if !only_the_arrival_row || self.run_cut_at_tool_boundary {
            return None;
        }
        self.inbox_wake_due.filter(|due| *due > now)
    }

    /// A created session core for command modules' unit tests (the private
    /// bookkeeping fields stay owned here).
    #[cfg(test)]
    pub(crate) fn test_core(store: Option<SessionFile>, cwd: String) -> Self {
        SessionCore {
            active_session_id: store.as_ref().map_or_else(
                || "test-session".to_string(),
                |store| store.session_id().to_string(),
            ),
            generation: String::new(),
            last_event_sequence: 0,
            store,
            cwd,
            steering: VecDeque::new(),
            follow_up: VecDeque::new(),
            busy: false,
            turn_started: false,
            unaccepted_turn_tail: None,
            created: true,
            attached_client_ids: Vec::new(),
            abort_requested: false,
            turn_cancelled: false,
            turn_completed: false,
            last_turn_error: None,
            last_user_refine_error: None,
            suppress_aborted_row: false,
            shutdown_requested: false,
            supervisor_lost: false,
            last_activity_ms: 0,
            compacting: false,
            running_tool_calls: std::collections::HashSet::new(),
            running_admission_ids: std::collections::HashSet::new(),
            tool_use_count: 0,
            auto_compaction_enabled: true,
            last_action_snapshot: Some(SessionActionSnapshot::default()),
            rlm_depth: 0,
            runtime_kind: "top-level".to_string(),
            decision_child: false,
            minted_board_path: None,
            subagent_effort: None,
            rlm_child_id: None,
            parent_active_session_id: None,
            parent_session_id: None,
            child_script: None,
            service_tier: None,
            active_service_tier: None,
            steering_mode: "all".to_string(),
            follow_up_mode: "one-at-a-time".to_string(),
            forced_all_steering: false,
            retry_abort_requested: false,
            queued_input_suspended: false,
            abort_suspended_queue: false,
            pending_next_turn: Vec::new(),
            active_action: None,
            inbox_wake_due: None,
            inbox_batch_allow_inline: true,
            inbox_shown_unaccepted: std::collections::BTreeSet::new(),
            run_cut_at_tool_boundary: false,
        }
    }
}
