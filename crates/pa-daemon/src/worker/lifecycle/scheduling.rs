use super::super::{response_failure, response_success, DaemonResponse, Worker};

impl Worker {
    /// Bind the live session's schedule catalog: register the artifact
    /// partition, rebind the stored jobs onto the live ids, and start (or
    /// wake) the scheduler. Runs at create and after every replacement swap.
    pub(crate) async fn bind_scheduled_jobs(&self) -> anyhow::Result<()> {
        let binding = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::scheduled_jobs::live_binding(&core)
        };
        if let Some((binding, artifact_dir)) = binding {
            self.scheduled.bind_session(binding, artifact_dir).await?;
        }
        Ok(())
    }

    /// `resume_queue`: the queue's queued work resumes (the turn runner
    /// drains the lanes when idle); the failure string is TS-verbatim for the empty queue.
    pub(crate) fn handle_resume_queue(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("resume_queue") {
            return response;
        }
        let (queued_at_transition, was_suspended) = {
            let mut recovery = self.recovery.lock().unwrap();
            let mut core = self.core.lock().unwrap();
            let has_queued_work = !core.steering.is_empty() || !core.follow_up.is_empty();
            // Persist only the idle parked transition. Active turns have already
            // picked their inputs out of these lanes; rewriting that snapshot
            // could erase their original recovery evidence. An idle compaction
            // picks nothing, so it checkpoints like any idle resume.
            let checkpoint_idle_resume = core.queued_input_suspended && !core.busy;
            if let (true, Some(journal)) = (checkpoint_idle_resume, recovery.as_mut()) {
                let lanes = crate::worker::queue_lanes(&core);
                let store = core.store.as_ref();
                let session_file = store.map(|store| store.path.to_string_lossy().to_string());
                // Keep pickup and cancellation blocked until this transition
                // is durable; failure leaves the live suspension unchanged.
                if let Err(error) = journal.record_queue_checkpoint(
                    &core.active_session_id,
                    store.map_or("", crate::session_store::SessionFile::session_id),
                    session_file.as_deref(),
                    has_queued_work,
                    "queue_resumed",
                    &lanes.steering,
                    &lanes.follow_up,
                    /*suspended*/ false,
                    /*turn_started*/ core.turn_started,
                ) {
                    eprintln!("pa-daemon: queue resume checkpoint failed: {error:#}");
                    return response_failure(
                        None,
                        "resume_queue",
                        "Could not persist queue resume state",
                        None,
                    );
                }
            }
            // Busy and already-resumed calls retain legacy behavior
            // without replacing the saved admission snapshot.
            let was_suspended = core.queued_input_suspended;
            core.queued_input_suspended = false;
            core.abort_suspended_queue = false;
            if !core.busy {
                core.abort_requested = false;
            }
            (has_queued_work, was_suspended)
        };
        if was_suspended {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
        // Only effects run after unlock; a concurrent later abort must not have
        // its suspension cleared again here.
        self.wake_queued_input();
        let has_queued_work = queued_at_transition || {
            let core = self.core.lock().unwrap();
            !core.steering.is_empty() || !core.follow_up.is_empty()
        };
        if !has_queued_work {
            return response_failure(None, "resume_queue", "No queued work to resume", None);
        }
        response_success(None, "resume_queue", None)
    }

    /// Clear the queued-input suspension and wake the turn runner so parked
    /// lanes drain; an owed continuation re-evaluates here too.
    pub(crate) fn resume_queued_input(&self) {
        let cleared = {
            let mut core = self.core.lock().unwrap();
            let was = core.queued_input_suspended;
            if was {
                core.queued_input_suspended = false;
                core.abort_suspended_queue = false;
                if !core.busy {
                    core.abort_requested = false;
                }
            }
            was
        };
        if cleared {
            let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
        }
        self.wake_queued_input();
    }

    /// Wake queued work and re-evaluate owed continuations without changing
    /// the suspension gate.
    pub(crate) fn wake_queued_input(&self) {
        self.work_notify.notify_one();
        if let Some(engine) = self.agent_engine.as_ref() {
            engine.retry_owed_goal_continuation();
        }
    }
}
