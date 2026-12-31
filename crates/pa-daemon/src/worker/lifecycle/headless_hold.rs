use super::super::{
    json, queued_completion_delivery_rows, response_success, DaemonResponse, SessionCore, Value,
    Worker,
};

impl Worker {
    /// The background lanes' outstanding work at a quiescence observation:
    /// live background work ([`crate::agent_engine::AgentSessionEngine::background_work_count`]:
    /// detached cells and live `bash()` handles) plus
    /// [`queued_completion_deliveries`]. Zero when nothing will wake the
    /// session. The ACP quiescence frames report it; the child-idle decision
    /// reads the narrower [`Self::pending_background_completions`], so a child
    /// that leaves a server running still settles.
    ///
    /// # Panics
    ///
    /// Panics when the session-core mutex is poisoned.
    pub(crate) fn outstanding_background_jobs(&self) -> u64 {
        let core = self.core.lock().unwrap();
        self.outstanding_background_jobs_locked(&core)
    }

    /// The same count over a held session-core guard: a caller that also reads
    /// the session summary takes both from one snapshot, so a completion
    /// notice cannot be dequeued into a new turn between the two reads. A
    /// finished handle's notice is admitted before the handle leaves the live
    /// set, so reading the live count first cannot miss a delivery.
    pub(crate) fn outstanding_background_jobs_locked(&self, core: &SessionCore) -> u64 {
        let live = self
            .agent_engine
            .as_ref()
            .map_or(0, |engine| engine.background_work_count());
        (live + queued_completion_deliveries(core)) as u64
    }

    /// The background completions still owed to this run: detached cells
    /// whose terminal notice is not yet admitted, plus
    /// [`queued_completion_deliveries`]. `get_state` reports it as
    /// `pendingBackgroundCompletions`, and the child wait holds on it
    /// ([`Self::wait_until_child_idle`]). The one intentional difference
    /// from [`crate::agent_engine::AgentSessionEngine::background_work_count`]: a live `bash()`
    /// handle alone does not count, since it may never end (a child that
    /// leaves a server running still settles).
    ///
    /// # Panics
    ///
    /// Panics when the session-core mutex is poisoned.
    pub(crate) fn pending_background_completions(&self) -> u64 {
        let detached = self.pending_detached_completions();
        (detached + queued_completion_deliveries(&self.core.lock().unwrap())) as u64
    }

    pub(super) fn pending_detached_completions_handle(
        &self,
    ) -> Option<std::sync::Arc<pa_core::kernel::shared::PendingDetachedCompletions>> {
        self.agent_engine
            .as_ref()
            .and_then(|engine| engine.live_handles())
            .and_then(|handles| handles.kernel_provisioner.upgrade())
            .map(|provisioner| provisioner.pending_detached_completions_handle())
    }

    /// Detached cells whose terminal notice is not yet admitted.
    pub(crate) fn pending_detached_completions(&self) -> usize {
        self.pending_detached_completions_handle()
            .map_or(0, |pending| pending.count())
    }

    /// The abort state the headless barrier treats as terminal: an abort
    /// that still owns the queue suspension. Compaction also sets
    /// `queued_input_suspended` (and `abort_requested` while interrupting a
    /// turn), so `abort_suspended_queue` tracks abort-owned suspension
    /// separately and clears on every queue resume or new turn admission.
    pub(super) fn headless_abort_terminal(core: &SessionCore) -> bool {
        core.shutdown_requested || (core.abort_suspended_queue && core.queued_input_suspended)
    }

    pub(super) fn headless_aborted_and_idle(&self) -> bool {
        let core = self.core.lock().unwrap();
        !core.busy && Self::headless_abort_terminal(&core)
    }

    fn headless_background_hold_locked(&self, core: &SessionCore, detached: usize) -> bool {
        if Self::headless_abort_terminal(core) {
            return false;
        }
        let live_bash = self.headless_bash_hold_count();
        let queued = if self.input_pauses.paused() {
            0
        } else {
            queued_completion_deliveries(core)
        };
        core.busy || detached > 0 || live_bash > 0 || queued > 0
    }

    #[cfg(test)]
    pub(super) fn headless_background_hold(&self) -> bool {
        let detached = self.pending_detached_completions();
        let core = self.core.lock().unwrap();
        self.headless_background_hold_locked(&core, detached)
    }

    fn headless_bash_hold_count(&self) -> usize {
        self.agent_engine.as_ref().map_or(0, |engine| {
            if engine.is_autonomous_enabled() {
                engine.kernel_background_bash_handle_count()
            } else {
                engine.pending_awaited_bash_snapshots()
            }
        })
    }

    pub(crate) async fn handle_wait_for_headless_completion(
        &self,
        payload: &Value,
    ) -> DaemonResponse {
        if let Err(response) = self.require_created("wait_for_headless_completion") {
            return response;
        }
        // The quiescence arm owns the abort exit inside
        // `wait_until_quiescent_or_aborted`: the barrier must not answer on
        // the abort alone while cancelled children are still settling. Past
        // that wait, an abort-owned suspension ends the hold.
        self.hold_for_background_completions(
            || self.wait_until_quiescent_or_aborted(payload),
            |core, detached| self.headless_background_hold_locked(core, detached),
        )
        .await;
        // The idle wait finished, so no turn holds the accounting state;
        // the snapshot read cannot interleave with a running turn.
        let status = self
            .engine
            .autonomous_status()
            .await
            .unwrap_or_else(pa_core::autonomous::disabled_autonomous_status);
        // The bash quiescence count and any terminal turn error ride the
        // status data as additive keys (the ACP settlement reads them; a
        // degraded status still answers).
        let (last_turn_error, last_user_refine_error) = {
            let core = self.core.lock().unwrap();
            (
                core.last_turn_error.clone(),
                core.last_user_refine_error.clone(),
            )
        };
        let mut data = serde_json::to_value(&status).unwrap_or(Value::Null);
        if let Some(object) = data.as_object_mut() {
            object.insert(
                "outstandingBackgroundJobs".to_string(),
                json!(self.outstanding_background_jobs()),
            );
            if let Some(error) = last_turn_error {
                object.insert("lastTurnError".to_string(), json!(error));
            }
            if let Some(error) = last_user_refine_error {
                object.insert("lastUserRefineError".to_string(), json!(error));
            }
        }
        response_success(None, "wait_for_headless_completion", Some(data))
    }
}

/// The completion notices still queued for delivery: `[bash-done]` rows,
/// pending cell deliveries (a full `[cell-done]` row or the coalesced inbox
/// arrival that covers one), and the coalesced inbox arrival rows that
/// cover a bash completion — a coalesced row covering both a cell and a
/// bash completion is one pending delivery, so it counts once.
pub(super) fn queued_completion_deliveries(core: &SessionCore) -> usize {
    queued_completion_delivery_rows(core)
}
