use super::super::{json, response_success, DaemonResponse, SessionCore, Value, Worker};
use super::headless_hold::queued_completion_deliveries;

impl Worker {
    /// The idle park shared by `wait_for_idle` and the headless barrier:
    /// register the permit before the flag check, or a turn that settles
    /// between the check and the await loses its wake
    /// (`notify_waiters` only reaches registered futures).
    pub(crate) async fn wait_until_idle(&self) {
        loop {
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.is_idle(&self.core.lock().unwrap()) {
                return;
            }
            idle.await;
        }
    }

    /// The idle predicate: no turn running, no owed refinement outcome
    /// pending emission (unless shutdown is requested), and no queued input
    /// left to run (or input paused).
    fn is_idle(&self, core: &SessionCore) -> bool {
        !core.busy
            && (!self.engine.refine_outcome_owed() || core.shutdown_requested)
            && (core.steering.is_empty() && core.follow_up.is_empty() || self.input_pauses.paused())
    }

    /// The idle wait, plus `waitForRlmQuiescence` (TS
    /// `waitForHeadlessCompletion`'s strong arm over `agent-session.ts`
    /// `waitForRlmQuiescence`): the barrier also owns descendant work - it
    /// holds past the session's idle until every tracked child run's
    /// settle funnel fires (after the terminal notice is delivered), and
    /// the settle loop re-runs the idle wait, so a settled child's
    /// terminal notice (a queued turn) drains inside the barrier exactly
    /// like TS's "work may start at the child-settlement boundary"
    /// re-check.
    pub(super) async fn wait_until_quiescent(&self, payload: &Value) {
        let children = if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) == Some(true)
        {
            self.agent_engine
                .as_ref()
                .and_then(|engine| engine.children.clone())
        } else {
            None
        };
        loop {
            self.wait_until_idle().await;
            let Some(children) = children.as_ref() else {
                return;
            };
            // Register the permit before the unsettled-work read: a run
            // that settles between the read and the await still wakes
            // this waiter.
            let settled = children.settle_notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if !children.any_running().await {
                // A settle funnel queues its terminal-notice follow-up BEFORE it
                // marks the run settled, so one more idle wait drains the owed
                // notices (and any parked refinement outcomes) before the
                // barrier answers.
                self.wait_until_idle().await;
                // A notice can start new child work during that drain (a settle
                // hook spawning a descendant): re-read before answering, so the
                // barrier holds for the new work too. The same verdict reads
                // the owed debt: a refinement child parks its outcome BEFORE
                // the settle funnel marks it settled, so this read order
                // (settled, then owed) cannot miss a park whose settle this
                // verdict observed.
                if !children.any_running().await
                    && (!self.engine.refine_outcome_owed()
                        || self.core.lock().unwrap().shutdown_requested)
                {
                    return;
                }
                continue;
            }
            settled.await;
        }
    }

    /// The parent's child wait (`wait_for_idle` with `waitForRlmQuiescence`,
    /// sent by the settle watcher and `collect`): the quiescence barrier,
    /// held while [`Self::pending_background_completions`] is non-zero, the
    /// same count the parent's busy check reads from `get_state`.
    async fn wait_until_child_idle(&self, payload: &Value) {
        if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) != Some(true) {
            self.wait_until_quiescent(payload).await;
            return;
        }
        self.hold_for_background_completions(
            || self.wait_until_quiescent(payload),
            |core, detached| {
                detached + queued_completion_deliveries(core) > 0 || !self.is_idle(core)
            },
        )
        .await;
    }

    /// Re-run `settle` until `held` reads false over the detached-cell count
    /// and the session core. An owed completion ends in a queued notice turn,
    /// whose end notifies idle, and a detached cell leaving the count wakes
    /// the release notify, so the re-check needs no poll.
    pub(super) async fn hold_for_background_completions<F: std::future::Future<Output = ()>>(
        &self,
        mut settle: impl FnMut() -> F,
        held: impl Fn(&SessionCore, usize) -> bool,
    ) {
        loop {
            // Register both permits before the reads: a completion or a
            // release that lands between the read and the await still wakes
            // this waiter. A cell queues its notice before it drops its hold,
            // so the notice turn's final idle can fire while the count is
            // still non-zero; the release notify covers that wake.
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            settle().await;
            // The handle is read after the settle wait: it is absent while
            // the core session builds.
            let detached_handle = self.pending_detached_completions_handle();
            let released = detached_handle.as_ref().map(|pending| pending.notified());
            tokio::pin!(released);
            if let Some(released) = released.as_mut().as_pin_mut() {
                released.enable();
            }
            // The detached count first: a cell queues its notice before it
            // leaves the count. Then the queued rows and the idle state under
            // one core lock: a notice the turn runner picks after the settle
            // wait has left the queue but made the session busy.
            let detached = detached_handle
                .as_ref()
                .map_or(0, |pending| pending.count());
            if !held(&self.core.lock().unwrap(), detached) {
                return;
            }
            match released.as_pin_mut() {
                Some(released) => tokio::select! {
                    () = idle => {}
                    () = released => {}
                },
                None => idle.await,
            }
        }
    }

    /// `wait_for_idle`: park until the session is idle or `timeoutMs` expires;
    /// expiry returns `timedOut: true` without stopping the session.
    /// `waitForRlmQuiescence` also holds until its RLM children settled and
    /// its owed background completions delivered (the parent-side settle
    /// watcher and `collect` wait out a child's whole subtree this way).
    pub(crate) async fn handle_wait_for_idle(&self, payload: &Value) -> DaemonResponse {
        let timed_out = if let Some(timeout_ms) = payload.get("timeoutMs").and_then(Value::as_u64) {
            tokio::select! {
                biased;
                () = self.wait_until_child_idle(payload) => false,
                () = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => true,
            }
        } else {
            self.wait_until_child_idle(payload).await;
            false
        };
        let data = timed_out.then(|| json!({"timedOut": true}));
        response_success(None, "wait_for_idle", data)
    }

    async fn wait_until_idle_or_aborted(&self) {
        loop {
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            {
                let core = self.core.lock().unwrap();
                if self.is_idle(&core) || (!core.busy && Self::headless_abort_terminal(&core)) {
                    return;
                }
            }
            idle.await;
        }
    }

    pub(super) async fn wait_until_quiescent_or_aborted(&self, payload: &Value) {
        let children = if payload.get("waitForRlmQuiescence").and_then(Value::as_bool) == Some(true)
        {
            self.agent_engine
                .as_ref()
                .and_then(|engine| engine.children.clone())
        } else {
            None
        };
        loop {
            self.wait_until_idle_or_aborted().await;
            let Some(children) = children.as_ref() else {
                // Without the quiescence arm an abort that owns the session
                // is terminal: the parked queue will not run.
                return;
            };
            let settled = children.settle_notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            let idle = self.idle_notify.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            // The quiescence arm defers the abort shortcut until every
            // tracked child settled: A2A cancellation aborts first and then
            // waits here, so the wait must not finish while cancelled
            // children are still settling.
            if self.headless_aborted_and_idle() && !children.any_running().await {
                return;
            }
            if !children.any_running().await {
                self.wait_until_idle_or_aborted().await;
                if self.headless_aborted_and_idle() && !children.any_running().await {
                    return;
                }
                if !children.any_running().await
                    && (!self.engine.refine_outcome_owed()
                        || self.core.lock().unwrap().shutdown_requested)
                {
                    return;
                }
                continue;
            }
            tokio::select! {
                () = settled => {}
                () = idle => {}
            }
        }
    }
}
