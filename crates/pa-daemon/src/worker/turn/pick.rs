use super::TurnRunner;
use crate::worker::{
    deliver_inbox_arrival_row_for_route_locked, gather_delivery_batch, Lane, QueuedItem,
    SessionCore, INBOX_ARRIVAL_QUEUE_KEY,
};
impl TurnRunner {
    /// Apply the parked refinement outcomes at the idle boundary through
    /// the engine's shared commit, then emit each one's durable rows and
    /// event here — sequenced by this runner so they never interleave with
    /// a turn's rows.
    pub(super) async fn apply_parked_refine_replies(&self) {
        while let Some((source, outcome)) = self.engine.apply_pending_refine_outcome().await {
            let origin = {
                let core = self.core.lock().unwrap();
                core.store
                    .as_ref()
                    .map(|store| (store.session_id().to_string(), core.generation.clone()))
            };
            if let Some((session_id, generation)) = origin {
                crate::worker::refinement::emit_refinement_outcome(
                    &self.core,
                    &self.events,
                    &session_id,
                    &generation,
                    source,
                    outcome,
                );
            }
            // The outcome's rows and event are out: release this outcome's
            // debt. A quiescence waiter holds on this debt, so the clear comes
            // after the emission, never at the apply's take.
            self.engine.clear_refine_outcome_owed();
            self.idle_notify.notify_waiters();
        }
    }

    /// Take the next delivery from `lane` and mark the session busy with
    /// it. An inbox arrival row delivers through
    /// [`deliver_inbox_arrival_row_locked`]; its accepted row consumes what
    /// it shows.
    pub(super) fn pick(
        &self,
        core: &mut SessionCore,
        lane: Lane,
        inbox: Option<&std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>>,
        allow_inline: bool,
    ) -> Vec<QueuedItem> {
        let mut items = gather_delivery_batch(core, lane);
        if let Some(inbox) = inbox {
            for item in items
                .iter_mut()
                .filter(|item| item.queue_key.as_deref() == Some(INBOX_ARRIVAL_QUEUE_KEY))
            {
                deliver_inbox_arrival_row_for_route_locked(
                    core,
                    item,
                    &self.inbox_arrivals,
                    inbox,
                    allow_inline,
                );
            }
        }
        core.running_admission_ids = items
            .iter()
            .filter_map(|item| item.admission_id.clone())
            .collect();
        core.busy = true;
        core.abort_requested = false;
        core.abort_suspended_queue = false;
        core.retry_abort_requested = false;
        core.run_cut_at_tool_boundary = false;
        core.running_tool_calls.clear();
        items
    }
}
