//! Worker construction and synchronous engine wiring.

use super::core_usage_store::CoreUsageStore;
use super::queue::{row_wakes_a_cell, steering_cuts_run, withdraw_drained_inbox_notice};
use super::turn::TurnRunner;
use super::{
    EventPump, SessionActionSnapshot, SessionCore, WorkNotify, Worker, WorkerConfig,
    WORKER_DECISION_CHILD_ENV, WORKER_TOKEN_ENV,
};
use crate::agent_engine::{AgentEngineConfig, AgentSessionEngine, SupervisorLinkConfig};
use crate::engine::{ScriptedEngine, SessionEngine};
use crate::peer::PeerGrantStore;
use crate::registration::RegistrationHandle;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

mod hooks;

fn build_core(config: &WorkerConfig) -> SessionCore {
    SessionCore {
        active_session_id: config.active_session_id.clone(),
        generation: crate::util::new_display_id(),
        last_event_sequence: 0,
        store: None,
        cwd: String::new(),
        steering: VecDeque::new(),
        follow_up: VecDeque::new(),
        busy: false,
        created: false,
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
        auto_compaction_enabled: true,
        // TS seeds `_lastSessionActionSnapshot` with the empty projection:
        // the first empty snapshot is not an update.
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
        running_tool_calls: std::collections::HashSet::new(),
        running_admission_ids: std::collections::HashSet::new(),
        tool_use_count: 0,
    }
}

fn kernel_cron_wiring(
    scheduled: &std::sync::Arc<crate::scheduled_jobs::ScheduledJobs>,
) -> pa_core::session_engine::runtime_wiring::KernelCronWiring {
    pa_core::session_engine::runtime_wiring::KernelCronWiring {
        store: std::sync::Arc::clone(scheduled.store()),
        binding: None,
        mutation_hook: Some(scheduled.mutation_hook()),
    }
}

fn supervisor_link_config(config: &WorkerConfig) -> SupervisorLinkConfig {
    SupervisorLinkConfig {
        socket_path: config.supervisor_socket_path.clone(),
        active_session_id: config.active_session_id.clone(),
        worker_token: config.token.clone(),
    }
}

#[derive(Clone, Copy)]
struct EngineBuildInputs<'a> {
    config: &'a WorkerConfig,
    script: &'a Option<serde_json::Value>,
    decision_child: bool,
    roster_link: &'a Arc<crate::supervisor_link::SupervisorLink>,
    worker_token: &'a String,
    scheduled: &'a Arc<crate::scheduled_jobs::ScheduledJobs>,
    queued_steering_probe: &'a Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    worker_cell_wake: &'a Arc<pa_core::kernel::cell_wake::CellWake>,
    inbox_engine_slot: &'a Arc<Mutex<Option<std::sync::Weak<AgentSessionEngine>>>>,
    agent_hooks: hooks::AgentHookInputs<'a>,
}

fn build_engine(
    inputs: EngineBuildInputs<'_>,
) -> (Arc<dyn SessionEngine>, Option<Arc<AgentSessionEngine>>) {
    let EngineBuildInputs {
        config,
        script,
        decision_child,
        roster_link,
        worker_token,
        scheduled,
        queued_steering_probe,
        worker_cell_wake,
        inbox_engine_slot,
        agent_hooks,
    } = inputs;
    let (engine, agent_engine): (
        std::sync::Arc<dyn SessionEngine>,
        Option<std::sync::Arc<crate::agent_engine::AgentSessionEngine>>,
    ) = if decision_child {
        // The Decision API child runs the decision engine; every other
        // session (scripted or not) runs the agent engine family.
        let engine: std::sync::Arc<dyn SessionEngine> =
            std::sync::Arc::new(crate::decision_engine::DecisionEngine::new(
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                &config.agent_dir,
                std::sync::Arc::clone(roster_link),
                config.active_session_id.clone(),
                worker_token.to_owned(),
            ));
        (engine, None)
    } else {
        // Scripted sessions serve the integration harness; sessions
        // without a script run the real agent engine.
        let mut agent_engine: Option<std::sync::Arc<crate::agent_engine::AgentSessionEngine>> =
            None;
        let engine: std::sync::Arc<dyn SessionEngine> = match script {
            // A `{"engine": "faux", ...}` script drives the real agent
            // engine over the scripted faux provider (verification only).
            Some(script) if script.get("engine") == Some(&serde_json::json!("faux")) => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                match AgentSessionEngine::new(AgentEngineConfig {
                    cwd,
                    agent_dir: config.agent_dir.clone(),
                    provider: None,
                    model: None,
                    api_key: None,
                    thinking: None,
                    session_dir: None,
                    session_file: None,
                    faux_script: Some(script.to_string()),
                    supervisor_link: Some(supervisor_link_config(config)),
                    telemetry_disabled: config.telemetry_disabled,
                    cron_store: Some(kernel_cron_wiring(scheduled)),
                    queued_steering_probe: (*queued_steering_probe).clone(),
                }) {
                    Ok(mut engine) => {
                        // The queue-backed wake installs before the
                        // engine is shared: its session builds then
                        // hand the same wake to every provisioner.
                        engine.set_worker_cell_wake(std::sync::Arc::clone(worker_cell_wake));
                        let concrete = std::sync::Arc::new(engine);
                        agent_engine = Some(std::sync::Arc::clone(&concrete));
                        concrete
                    }
                    // Runtime construction failed: degrade to the echo engine.
                    Err(_) => std::sync::Arc::new(ScriptedEngine::default()),
                }
            }
            Some(script) => {
                std::sync::Arc::new(ScriptedEngine::from_value(script).unwrap_or_default())
            }
            None => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                match AgentSessionEngine::new(AgentEngineConfig {
                    cwd,
                    agent_dir: config.agent_dir.clone(),
                    provider: std::env::var("PRIME_AGENT_MODEL_PROVIDER").ok(),
                    model: std::env::var("PRIME_AGENT_MODEL").ok(),
                    api_key: None,
                    thinking: None,
                    session_dir: None,
                    session_file: None,
                    faux_script: None,
                    supervisor_link: Some(supervisor_link_config(config)),
                    telemetry_disabled: config.telemetry_disabled,
                    cron_store: Some(kernel_cron_wiring(scheduled)),
                    queued_steering_probe: (*queued_steering_probe).clone(),
                }) {
                    Ok(mut engine) => {
                        engine.set_worker_cell_wake(std::sync::Arc::clone(worker_cell_wake));
                        let concrete = std::sync::Arc::new(engine);
                        agent_engine = Some(std::sync::Arc::clone(&concrete));
                        concrete
                    }
                    // Runtime construction failed: degrade to the echo engine.
                    Err(_) => std::sync::Arc::new(ScriptedEngine::default()),
                }
            }
        };
        // The turn-stop probe's inbox seam: the live inbox the
        // background-wake rule reads hangs on the agent engine, so
        // the slot built with the probe takes it here.
        *inbox_engine_slot.lock().unwrap() = agent_engine.as_ref().map(std::sync::Arc::downgrade);
        // The goal continuation seam (TS `getContinuationMessages`):
        // the worker owns the queue and gates, the engine owns the mint.
        if let Some(concrete) = agent_engine.as_ref() {
            hooks::install_agent_hooks(concrete, agent_hooks);
        }
        (engine, agent_engine)
    };
    (engine, agent_engine)
}

fn build_auxiliary_surfaces(
    config: &WorkerConfig,
    engine: &Arc<dyn SessionEngine>,
    core: &Arc<Mutex<SessionCore>>,
    events: &Arc<EventPump>,
    idle_notify: &Arc<Notify>,
) -> (
    crate::side_question::SideQuestionManager,
    crate::compaction::CompactionManager,
    crate::branch_navigation::TreeNavigation,
    crate::session_export::ExportCommands,
    pa_core::mcp::McpManager,
    crate::session_navigation::SessionNavigation,
) {
    let side_questions = crate::side_question::SideQuestionManager::new(
        std::sync::Arc::clone(engine),
        std::sync::Arc::clone(events),
        config.active_session_id.clone(),
    );
    let compaction = crate::compaction::CompactionManager::new(
        std::sync::Arc::clone(engine),
        std::sync::Arc::clone(events),
        Arc::clone(core),
        config.active_session_id.clone(),
        config.agent_dir.clone(),
    );
    let tree_navigation = crate::branch_navigation::TreeNavigation::new(
        std::sync::Arc::clone(engine),
        Arc::clone(core),
        Arc::clone(idle_notify),
    );
    let exports = crate::session_export::ExportCommands::new(
        std::sync::Arc::clone(engine),
        Arc::clone(core),
        config.agent_dir.clone(),
    );
    // The session-scoped ACP MCP manager: auth storage construction is
    // blocking, so the builder runs off the async runtime.
    let agent_dir = config.agent_dir.clone();
    let acp_mcp = pa_core::mcp::McpManager::new(pa_core::mcp::McpManagerOptions {
        auth_storage: pa_core::auth::AuthStorage::create(&agent_dir),
        get_user_servers: Box::new(|| None),
        begin_login: None,
        agent_dir: Some(agent_dir),
        get_catalog_sources: None,
        remote_source: None,
        probe_override: None,
    });
    let navigation = crate::session_navigation::SessionNavigation::new(
        std::sync::Arc::clone(engine),
        Arc::clone(core),
    );
    (
        side_questions,
        compaction,
        tree_navigation,
        exports,
        acp_mcp,
        navigation,
    )
}

impl Worker {
    /// Build the worker: core, engine, and the sink/hook wiring between them.
    ///
    /// # Panics
    ///
    /// The wired closures panic on a poisoned session-core mutex.
    #[must_use]
    pub fn new(config: WorkerConfig, registration: Option<RegistrationHandle>) -> Self {
        let events = Arc::new(EventPump::new());
        let supervisor_claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = build_core(&config);
        let active_session_id = config.active_session_id.clone();
        let script = config.script.clone();
        let core = Arc::new(Mutex::new(core));
        let inbox_arrivals = pa_core::session_engine::inbox::InboxArrivals::default();
        // TS `_steeringStopPending`: a queued steer stops the running turn
        // at its next boundary — the follow-up lane never stops the run.
        // A background wake row never stops a running turn; it delivers
        // at the turn's natural end instead.
        // The probe's inbox seam: the engine that owns the live inbox is
        // built after the probe (the probe rides the engine's own
        // config), so the slot below takes the engine's weak handle
        // once it exists.
        let inbox_engine_slot: Arc<
            Mutex<Option<std::sync::Weak<crate::agent_engine::AgentSessionEngine>>>,
        > = Arc::new(Mutex::new(None));
        let queued_steering_probe: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> = Some({
            let core = Arc::clone(&core);
            let probe_inbox = Arc::clone(&inbox_engine_slot);
            std::sync::Arc::new(move || {
                let inbox = probe_inbox
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .and_then(|engine| engine.inbox());
                steering_cuts_run(
                    &core
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    inbox.as_ref(),
                )
            })
        });
        // Shared worker recovery journal: the turn runner persists queue
        // snapshots, `serve` opens the file, commands record busy state.
        let recovery = Arc::new(Mutex::new(None));
        // The worker's queue-backed cell wake: the pending predicate
        // reads the live steering lane (wakeable rows only — a cell-done
        // row never detaches a later cell), so an arrival that lands while
        // the model is still streaming the tool call ends the cell's wait
        // at once instead of waiting out the budget. Every work wake
        // requests it; the agent engine installs it before it is shared.
        let wake_core = Arc::clone(&core);
        let cell_wake_pending: pa_core::kernel::cell_wake::CellWakePending =
            std::sync::Arc::new(move || {
                let core = wake_core
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                core.steering.iter().any(row_wakes_a_cell)
            });
        let disarm_core = Arc::clone(&core);
        let on_cell_interrupt: pa_core::kernel::cell_wake::CellWakeOnInterrupt =
            std::sync::Arc::new(move || {
                let mut core = disarm_core
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                super::queue::disarm_background_wake_rows(&mut core);
            });
        let worker_cell_wake = std::sync::Arc::new(
            pa_core::kernel::cell_wake::CellWake::with_pending(cell_wake_pending)
                .with_on_interrupt(on_cell_interrupt),
        );
        let work_notify = Arc::new(WorkNotify::new(std::sync::Arc::clone(&worker_cell_wake)));
        let idle_notify = Arc::new(Notify::new());
        // The supervisor link and worker token for roster pushes: one
        // construction shared by the turn runner and the command arms
        // (identical dial path). The config field is the one supervisor-
        // socket source.
        let roster_link = std::sync::Arc::new(crate::supervisor_link::SupervisorLink::new(
            config.supervisor_socket_path.clone(),
        ));
        let worker_token = std::env::var(WORKER_TOKEN_ENV).unwrap_or_default();
        let roster_delta_sequence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let input_pauses = crate::session_input_pause::InputPauseTable::new();
        // The shared pane-reporter slot: the worker binds it at create and
        // the turn runner reads it at every boundary (a slot, not a
        // snapshot, so a create-time rebind reaches the runner too).
        let herdr_slot =
            std::sync::Arc::new(std::sync::Mutex::new(crate::herdr::HerdrReporter::default()));
        // The reporter epoch shared with every reporter the worker
        // starts: a rebind bumps it so the replaced task drops its
        // queued boundary events instead of flushing them.
        let herdr_generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // The worker's prompt-admission registry: shared with the turn
        // runner (the commit happens at turn start).
        let prompt_admissions = crate::prompt_admission::WorkerAdmissions::new();
        // Created before the session engine: `rlm_heartbeat.*` requests
        // write the shared cron store.
        let user_bash = std::sync::Arc::new(crate::user_bash::UserBash::new());
        let scheduled = std::sync::Arc::new(crate::scheduled_jobs::ScheduledJobs::new(
            Arc::clone(&core),
            Arc::clone(&work_notify),
            std::sync::Arc::clone(&user_bash),
            Arc::clone(&events),
            Arc::clone(&recovery),
        ));
        // The coalescing arrival batch the queued short notice covers:
        // shared by the kernel-notice sink and the agent-message
        // delivery route, so both classes extend the same batch.
        // The turn runner's passivation context: shared by both engine
        // branches below (the roster context after them moves the worker
        // token into its queue; the decision engine takes a clone).
        let passivation = crate::worker::turn::PassivationContext {
            agent_dir: config.agent_dir.clone(),
            link: Arc::clone(&roster_link),
            worker_token: worker_token.clone(),
        };
        // The Decision API child flag rides the worker's launch env (the
        // durable create command's `decisionChild`): the worker runs the
        // decision engine instead of the agent engine.
        let decision_child =
            std::env::var_os(WORKER_DECISION_CHILD_ENV).is_some_and(|value| value == "1");
        // The flag reaches the summary (`decisionChild`): the agents view
        // hides System 1 children from the user; costs still roll up.
        if decision_child {
            core.lock().unwrap().decision_child = true;
        }
        let (engine, agent_engine) = build_engine(EngineBuildInputs {
            config: &config,
            script: &script,
            decision_child,
            roster_link: &roster_link,
            worker_token: &worker_token,
            scheduled: &scheduled,
            queued_steering_probe: &queued_steering_probe,
            worker_cell_wake: &worker_cell_wake,
            inbox_engine_slot: &inbox_engine_slot,
            agent_hooks: hooks::AgentHookInputs {
                core: &core,
                work_notify: &work_notify,
                recovery: &recovery,
                events: &events,
                idle_notify: &idle_notify,
                scheduled: &scheduled,
                inbox_arrivals: &inbox_arrivals,
                agent_dir: &config.agent_dir,
            },
        });
        if let Some(concrete) = agent_engine.as_ref() {
            concrete.set_usage_store(std::sync::Arc::new(CoreUsageStore {
                core: Arc::clone(&core),
                usage_reports: crate::usage_report::UsageReports::spawn(
                    Arc::clone(&roster_link),
                    worker_token.clone(),
                ),
            }));
        }
        // The live roster activity feed (TS `observeRosterEvent`): busy
        // flips and trigger events coalesce into `worker_roster_delta`
        // pushes. Every engine family runs it — a decision child's busy
        // and completion transitions publish to roster subscribers like
        // any other session's.
        let roster_pushes =
            crate::roster_activity::RosterPushQueue::spawn(crate::worker::RosterPushContext {
                core: Arc::clone(&core),
                engine: std::sync::Arc::clone(&engine),
                user_bash: std::sync::Arc::clone(&user_bash),
                roster_link: Arc::clone(&roster_link),
                worker_token,
                worker_instance_id: config.worker_instance_id.clone(),
                roster_delta_sequence: std::sync::Arc::clone(&roster_delta_sequence),
            });
        crate::roster_activity::spawn_roster_activity_watch(&events, roster_pushes.clone());
        if let Some(concrete) = agent_engine.as_ref() {
            let queue = roster_pushes.clone();
            concrete.set_roster_push_hook(std::sync::Arc::new(move || queue.push()));
        }
        if let Some(children) = agent_engine
            .as_ref()
            .and_then(|engine| engine.children.as_ref())
        {
            crate::roster_activity::spawn_running_children_watch(children, roster_pushes.clone());
            if let Some(registration) = registration.as_ref() {
                crate::roster_activity::spawn_child_outcome_republish_watch(registration, children);
            }
        }
        // The turn runner drives the engine's queued prompts; every engine
        // needs it — a refinement or decision child without a runner never
        // dequeues its first prompt.
        let runner = TurnRunner {
            recovery: Arc::clone(&recovery),
            core: Arc::clone(&core),
            input_pauses: input_pauses.clone(),
            prompt_admissions: prompt_admissions.clone(),
            work_notify: Arc::clone(&work_notify),
            idle_notify: Arc::clone(&idle_notify),
            events: events.clone(),
            engine: std::sync::Arc::clone(&engine),
            active_session_id,
            roster_pushes: roster_pushes.clone(),
            user_bash: std::sync::Arc::clone(&user_bash),
            passivation,
            herdr: std::sync::Arc::clone(&herdr_slot),
            inbox_arrivals: std::sync::Arc::clone(&inbox_arrivals),
            inbox_engine: agent_engine.as_ref().map(std::sync::Arc::downgrade),
        };
        tokio::spawn(async move {
            runner.run().await;
        });
        let (side_questions, compaction, tree_navigation, exports, acp_mcp, navigation) =
            build_auxiliary_surfaces(&config, &engine, &core, &events, &idle_notify);
        // The scheduling seam: heartbeat fires route into the session's
        // durable inbox (class `heartbeat`) instead of injecting the full
        // delivery row, once the worker's engine exists.
        if let Some(engine) = &agent_engine {
            scheduled.set_inbox_seam(
                std::sync::Arc::downgrade(engine),
                std::sync::Arc::clone(&inbox_arrivals),
                config.agent_dir.clone(),
            );
        }
        // The worker's post-drain inbox seam: every session build copies
        // it onto the freshly opened store, and the kernel's read handler
        // runs it so drained wake rows retract or re-render (the drain
        // sweep: the batch trim, the reminder re-render, the twin
        // re-sync, the progress-note clear, the settled checkpoint) —
        // and the queue strip refreshes for subscribed clients.
        let hook_engine = std::sync::Arc::clone(&engine);
        if let Some(engine) = &agent_engine {
            let hook_core = Arc::clone(&core);
            let hook_arrivals = std::sync::Arc::clone(&inbox_arrivals);
            let hook_events = Arc::clone(&events);
            let hook_recovery = Arc::clone(&recovery);
            engine.set_inbox_read_hook(std::sync::Arc::new(
                move |inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>| {
                    if withdraw_drained_inbox_notice(
                        &hook_recovery,
                        &hook_core,
                        &hook_arrivals,
                        inbox,
                        hook_engine.as_ref(),
                    ) {
                        // The projection recomputes under the emission
                        // lock, so a concurrent admission's strip state
                        // is never overwritten by a stale copy.
                        let _ = crate::worker::summary::emit_action_update_fresh(
                            &hook_core,
                            &hook_events,
                        );
                    }
                },
            ));
        }
        Worker {
            config,
            bound_socket_identity: std::sync::Mutex::new(None),
            listener_close_requested: tokio::sync::Notify::new(),
            listener_closed: tokio::sync::Notify::new(),
            registration,
            supervisor_claims,
            core,
            engine,
            agent_engine,
            roster_link: Arc::clone(&roster_link),
            roster_delta_sequence,
            work_notify,
            idle_notify,
            session_attachments: std::sync::Mutex::new(std::collections::HashMap::new()),
            released_attach_tokens: std::sync::Mutex::new(std::collections::HashSet::new()),
            connection_sinks: std::sync::Mutex::new(Vec::new()),
            events,
            model_catalog_refresh_gate: std::sync::Arc::new(
                crate::model_catalog::RefreshGate::default(),
            ),
            recovery,
            side_questions,
            peer_grants: PeerGrantStore::new(),
            compaction,
            tree_navigation,
            context_tree: std::sync::Arc::new(crate::context_tree_cache::ContextTreeCache::new()),
            exports,
            acp_mcp: std::sync::Arc::new(std::sync::Mutex::new(acp_mcp)),
            user_bash,
            roster_pushes,
            agent_messages: crate::agent_message_ingest::AgentMessageIngest::new(),
            input_pauses,
            inbox_arrivals,
            navigation,
            prompt_admissions,
            scheduled,
            herdr: std::sync::Arc::clone(&herdr_slot),
            herdr_generation: std::sync::Arc::clone(&herdr_generation),
            create_gate: tokio::sync::Mutex::new(()),
            replacement_gate: tokio::sync::Mutex::new(()),
        }
    }
}
