use super::super::queue::{
    admit_autonomous_follow_up, admit_goal_follow_up, admit_inbox_notice, admit_kernel_notice,
    checkpoint_queue_recovery, clear_withdrawn_progress_note, is_goal_context_item,
    withdraw_bash_completion_notice, Lane, QueueCheckpoint,
};
use super::super::{emit_worker_event_with, EventPump, SessionCore, WorkNotify};
use crate::agent_engine::AgentSessionEngine;
use crate::autonomous_continuation::AUTONOMOUS_QUEUE_KEY;
use crate::engine::SessionEngine;
use crate::scheduled_jobs::ScheduledJobs;
use pa_core::session_engine::inbox::InboxArrivals;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
pub(super) struct AgentHookInputs<'a> {
    pub(super) core: &'a Arc<Mutex<SessionCore>>,
    pub(super) work_notify: &'a Arc<WorkNotify>,
    pub(super) recovery: &'a Arc<Mutex<Option<crate::journal::WorkerRecoveryJournal>>>,
    pub(super) events: &'a Arc<EventPump>,
    pub(super) idle_notify: &'a Arc<tokio::sync::Notify>,
    pub(super) scheduled: &'a Arc<ScheduledJobs>,
    pub(super) inbox_arrivals: &'a InboxArrivals,
    pub(super) agent_dir: &'a Path,
}

pub(super) fn install_agent_hooks(concrete: &Arc<AgentSessionEngine>, inputs: AgentHookInputs<'_>) {
    let AgentHookInputs {
        core,
        work_notify,
        recovery,
        events,
        idle_notify,
        scheduled,
        inbox_arrivals,
        agent_dir,
    } = inputs;
    // The in-run autonomous continuation seam: the hook holds
    // itself weakly through the registered arc.
    concrete.register_arc();
    let sink_core = Arc::clone(core);
    let sink_notify = Arc::clone(work_notify);
    let autonomous_sink: crate::agent_engine::AutonomousAdmission = {
        let sink_core = Arc::clone(&sink_core);
        let sink_notify = Arc::clone(&sink_notify);
        let sink_recovery = Arc::clone(recovery);
        std::sync::Arc::new(move |text| {
            admit_autonomous_follow_up(&sink_recovery, &sink_core, &sink_notify, text);
        })
    };
    concrete.set_autonomous_admission(autonomous_sink);
    let purge_core = Arc::clone(core);
    let purge_recovery = Arc::clone(recovery);
    let purge_engine = Arc::downgrade(concrete);
    let autonomous_purge: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
        {
            let mut core = purge_core.lock().unwrap();
            core.follow_up
                .retain(|item| item.queue_key.as_deref() != Some(AUTONOMOUS_QUEUE_KEY));
            core.steering
                .retain(|item| item.queue_key.as_deref() != Some(AUTONOMOUS_QUEUE_KEY));
            if let Some(engine) = purge_engine.upgrade() {
                clear_withdrawn_progress_note(&core, engine.as_ref());
            }
        }
        // The withdraw settles the rows: dropping the last
        // queued row must not leave busy=true promising a
        // revive (mid-turn stays busy until its own `turn_end`).
        checkpoint_queue_recovery(
            &purge_recovery,
            &purge_core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    });
    concrete.set_autonomous_queue_purge(autonomous_purge);
    let probe_core = Arc::clone(core);
    let probe: crate::engine::SessionInputProbe = Arc::new(move || {
        let core = probe_core.lock().unwrap();
        core.queued_input_suspended || !core.steering.is_empty() || !core.follow_up.is_empty()
    });
    let sink_core = Arc::clone(core);
    let sink_events = Arc::clone(events);
    let sink_notify = Arc::clone(work_notify);
    let sink_recovery = Arc::clone(recovery);
    // Weak engine reference: the engine holds this sink, so a
    // strong one would pin it forever.
    let sink_engine = std::sync::Arc::downgrade(concrete);
    let sink: crate::engine::GoalAdmissionSink = Arc::new(move |work| {
        // The item's OWN pending handle, cloned before the
        // admission: the release touches exactly this mint's
        // guard, never the mutable mirror a rebuilt core re-swaps.
        let pending_handle = match &work {
            crate::engine::GoalTurnEndWork::Continuation(item)
            | crate::engine::GoalTurnEndWork::BudgetLimitSteer(item) => item.pending_handle.clone(),
        };
        admit_goal_follow_up(&sink_recovery, &sink_core, &sink_events, &sink_notify, work);
        if sink_engine.upgrade().is_none() {
            return;
        }
        // The queue admitted the minted continuation: the guard
        // releases now, so the next boundary may mint again.
        AgentSessionEngine::release_goal_continuation_handle(pending_handle.as_ref());
    });
    // TS `_clearQueuedGoalContexts`: withdraw queued minted
    // goal-context turns.
    let purge_core = Arc::clone(core);
    let purge_recovery = Arc::clone(recovery);
    let purge_engine = Arc::downgrade(concrete);
    let queue_purge: std::sync::Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        {
            let mut core = purge_core.lock().unwrap();
            core.steering.retain(|item| !is_goal_context_item(item));
            core.follow_up.retain(|item| !is_goal_context_item(item));
            if let Some(engine) = purge_engine.upgrade() {
                clear_withdrawn_progress_note(&core, engine.as_ref());
            }
        }
        // Same settle as the autonomous withdraw: a pause/clear
        // cannot leave busy=true.
        checkpoint_queue_recovery(
            &purge_recovery,
            &purge_core,
            QueueCheckpoint::Settle {
                operation: "queue_purged",
            },
        );
    });
    concrete.set_goal_admission(probe, sink, queue_purge);
    concrete.wire_refine_child_terminal(Arc::clone(work_notify), Arc::clone(idle_notify));
    let late_core = Arc::clone(core);
    let late_events = Arc::clone(events);
    concrete.set_late_agent_message_sink(std::sync::Arc::new(move |tool_call_id, message| {
        let wire = pa_core::sent_agent_message_json(&message);
        crate::user_bash::emit_session_event_frame(
            &late_core,
            &late_events,
            serde_json::json!({
                "type": "ipython_sent_agent_message",
                "toolCallId": tool_call_id,
                "message": wire,
            }),
        );
    }));
    // The settled-child kernel release's registered-jobs gate
    // (TS #2483's `canPassivateSettledSession`
    // `hasRegisteredCronJob`): the release defers while this
    // session still owns an active or paused scheduled job
    // (a cron or heartbeat run must not lose its kernel).
    let jobs_core = Arc::clone(core);
    let jobs_store = std::sync::Arc::clone(scheduled.store());
    concrete.set_registered_jobs_probe(std::sync::Arc::new(move || {
            let active_session_id = {
                jobs_core
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active_session_id
                    .clone()
            };
            match jobs_store.try_list() {
                Ok(jobs) => jobs.into_iter().any(|job| {
                    job.active_session_id == active_session_id
                        && matches!(
                            job.status,
                            pa_core::cron::JobStatus::Active
                                | pa_core::cron::JobStatus::Paused
                        )
                }),
                Err(error) => {
                    eprintln!(
                        "pa-daemon: failed to read cron store for registered-jobs probe; deferring passivation: {error}"
                    );
                    true
                }
            }
        }));
    // The live compaction summary-delta sink: every summarizer
    // text delta reaches clients as one ephemeral frame (never
    // persisted, never a roster trigger).
    let summary_core = Arc::clone(core);
    let summary_events = Arc::clone(events);
    let summary_sink: pa_core::session_engine::compaction_exec::SummaryDeltaSink =
        Arc::new(move |delta| {
            emit_worker_event_with(
                &summary_core,
                &summary_events,
                crate::compaction::compaction_summary_delta_event(delta),
            );
        });
    concrete.set_compaction_summary_sink(summary_sink);
    let reset_core = Arc::clone(core);
    let reset_events = events.clone();
    let reset_sink: pa_core::session_engine::compaction_exec::SummaryResetSink =
        Arc::new(move || {
            emit_worker_event_with(
                &reset_core,
                &reset_events,
                crate::compaction::compaction_summary_reset_event(),
            );
        });
    concrete.set_compaction_summary_reset_sink(reset_sink);
    // The kernel-notice wake seam (TS `_promptInjectedMessage`
    // for `bash.completed` and `factory.progress`): the handlers
    // validate, the sinks admit/withdraw through the queue lanes.
    // With the agent inbox enabled (default), the notice's message
    // lands in the session's durable inbox and ONE coalesced wake
    // row announces it (inlining 1-2 items when quiet, or summary-only
    // under bursts/swarms/`mode: "pull"`).
    let notice_engine = std::sync::Arc::downgrade(concrete);
    let notice_core = Arc::clone(core);
    let notice_notify = Arc::clone(work_notify);
    let notice_recovery = Arc::clone(recovery);
    let notice_agent_dir = agent_dir.to_path_buf();
    // The coalescing batch the queued notice row covers (routing
    // state, reset when the row delivers or clears). The
    // consumed-bash withdrawal shares it: a collected handle
    // trims the same batch its arrival grew. The worker field
    // keeps the batch shared with the agent-message route too.
    let arrivals_for_sink = std::sync::Arc::clone(inbox_arrivals);
    let arrivals_for_consumed = std::sync::Arc::clone(&arrivals_for_sink);
    let notice_sink: crate::engine::KernelNoticeSink = Arc::new(move |mut notice| {
        let Some(engine) = notice_engine.upgrade() else {
            return;
        };
        if engine.session_is_closed() {
            return;
        }
        // An orphaned worker runs no turn nobody watches: the
        // notice waits in the durable inbox for the next open.
        // The inbox holds text, so a rich notice keeps its text.
        if notice_core.lock().unwrap().supervisor_lost {
            notice.row.content = pa_types::ai::UserContent::Text(notice.row.content.text());
            if let (Some(inbox), Some(fields)) = (
                engine.inbox(),
                pa_core::session_engine::inbox::inbox_notice_fields(&notice),
            ) {
                let now = pa_core::autonomous::now_millis();
                let _ = engine.push_to_live_inbox_unbounded(&inbox, fields, now);
            }
            return;
        }
        // Revalidated inside the admission's lock section: the
        // close paths mark the session BEFORE clearing the lanes.
        let closed = || engine.session_is_closed();
        if crate::agent_inbox::inbox_enabled(&engine.cwd(), &notice_agent_dir) {
            if let (Some(inbox), Some(fields)) = (
                engine.inbox(),
                pa_core::session_engine::inbox::inbox_notice_fields(&notice),
            ) {
                let admitted = admit_inbox_notice(
                    &notice_recovery,
                    &notice_core,
                    &notice_notify,
                    &inbox,
                    &arrivals_for_sink,
                    fields,
                    Lane::Steering,
                    closed,
                    Some(engine.as_ref()),
                );
                if admitted.is_ok() {
                    return;
                }
                // The store moved on between the capture and
                // the identity-checked push (a replacement
                // retired it): the notice must never vanish —
                // steer the full row like the inbox-off lane.
            }
        }
        admit_kernel_notice(
            &notice_recovery,
            &notice_core,
            &notice_notify,
            notice,
            closed,
        );
    });
    crate::agent_inbox::spawn_inbox_reminder(
        std::sync::Arc::downgrade(concrete),
        core,
        work_notify,
        recovery,
        agent_dir,
    );
    let withdraw_core = Arc::clone(core);
    let withdraw_recovery = Arc::clone(recovery);
    let withdraw_engine = Arc::downgrade(concrete);
    let consumed: crate::engine::BashConsumedSink = Arc::new(move |notice| {
        let engine = withdraw_engine.upgrade();
        // The consumed collection drains the pushed inbox
        // message too (the auto-read-on-collection parity):
        // a handle collected through its result leaves no
        // waiting bash-done.
        let inbox = engine.as_ref().and_then(|engine| engine.inbox());
        withdraw_bash_completion_notice(
            &withdraw_recovery,
            &withdraw_core,
            inbox.as_ref().map(|store| (store, &arrivals_for_consumed)),
            &notice,
            engine.as_deref().map(|engine| engine as &dyn SessionEngine),
        );
    });
    concrete.set_kernel_notice_sinks(notice_sink, consumed);
    // The accepted note frames as a session event on the pump.
    let note_core = Arc::clone(core);
    let note_events = Arc::clone(events);
    let note_emit: pa_core::session_engine::rlm_host::RlmProgressNoteEmit =
        Arc::new(move |message, timestamp| {
            emit_worker_event_with(
                &note_core,
                &note_events,
                json!({
                    "type": "rlm_progress_note",
                    "message": message,
                    "timestamp": timestamp,
                }),
            );
        });
    concrete.set_progress_note_emit(note_emit);
}
