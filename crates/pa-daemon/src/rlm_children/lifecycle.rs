//! The child-lifecycle concern: session creation (create/launch), the
//! prompt/kill/close routing, settle watching with its notices, and the
//! spawn-admission outbox types (`CreatedSessionIds`, `CreatedChild`).
use pa_core::session_engine::rlm_host::RlmSpawnKind;
use pa_core::session_engine::semantic_edges::ChildCancelledReason;

use super::run_state::{RunEvent, RunVerdict};
use super::{
    anyhow, cap_text, compact_rlm_text, create_rlm_child_failure_message,
    create_rlm_child_terminal_notice, json, now_ms, Arc, ChildCloseReason, ChildObservationSource,
    ChildRecord, Context, CustomMessage, DaemonCommand, DaemonSessionLifecycle, Duration, Map,
    Mutex, ParentIdentity, Path, PromptInput, RefineChildOutcome, Result, RlmChildTerminalNotice,
    SupervisorChildSessionsInner, Value, ANSWER_TEXT_MAX_CHARS, CREATE_TIMEOUT_MS,
    IDLE_WAIT_GRACE_MS, KILL_TIMEOUT_MS, NOTICE_DELIVERY_TIMEOUT_MS, PROMPT_TIMEOUT_MS,
    RUNTIME_METADATA_PROMPT_MAX, STATE_TIMEOUT_MS, WATCH_MAX_UNREACHABLE_POLLS,
    WATCH_POLL_INTERVAL_MS, WATCH_SETTLE_GRACE_MS, WATCH_WAIT_SLICE_MS,
};

/// Parsed ids of one created child session.
struct CreatedSessionIds {
    active_session_id: String,
    session_id: Option<String>,
    session_file: Option<String>,
    session_name: Option<String>,
}

pub(super) struct CreatedChild {
    pub(super) active_session_id: String,
    pub(super) session_id: Option<String>,
    pub(super) session_file: Option<String>,
    pub(super) session_name: Option<String>,
    pub(super) session_dir: String,
    pub(super) summary_rlm_depth: Option<u64>,
}

impl CreatedChild {
    fn from_summary(summary: &Value, session_dir: &Path) -> Result<Self> {
        let ids = SupervisorChildSessionsInner::created_summary_ids(summary)?;
        Ok(Self {
            active_session_id: ids.active_session_id,
            session_id: ids.session_id,
            session_file: ids.session_file,
            session_name: ids.session_name,
            session_dir: session_dir.to_string_lossy().to_string(),
            summary_rlm_depth: summary.get("rlmDepth").and_then(Value::as_u64),
        })
    }
}

/// The plain text of a custom row's content (the notice turn's model
/// prompt); `None` for non-text content shapes.
fn custom_message_text(message: &CustomMessage) -> Option<String> {
    match &message.content {
        pa_types::ai::UserContent::Text(text) => Some(text.clone()),
        pa_types::ai::UserContent::Blocks(_) => None,
    }
}

impl SupervisorChildSessionsInner {
    /// Create one child session over the supervisor link (no prompt yet);
    /// `model` is the resolved `provider/id` selector.
    ///
    /// `launch_env` is the environment the child's worker process runs
    /// in: the parent worker's own env (filtered) for an `rlm.spawn`
    /// child — TS runs those in-process inside the parent worker, so
    /// parity means the child inherits the parent's environment — or
    /// the minimal TS set for a depth-0 `create_session` root.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn create_child(
        &self,
        child_id: &str,
        name: Option<&str>,
        // The spawned task's prompt, mirrored into the create runtime
        // metadata (`None` for a depth-0 resident session).
        prompt: Option<&str>,
        depth: u32,
        model: &str,
        thinking: Option<&str>,
        subagent_effort: Option<pa_types::ai::SubagentEffort>,
        kind: RlmSpawnKind,
        cwd: &str,
        session_dir: &Path,
        // The parent's in-flight turn request the child anchors to (TS
        // `spawnedByRequestId` rides the child's session options, never
        // the runtime metadata).
        spawned_by_request_id: Option<&str>,
        runtime_metadata: Option<Value>,
        identity: &ParentIdentity,
        launch_env: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<CreatedChild> {
        let mut config = json!({
            "cwd": cwd,
            "sessionDir": session_dir.to_string_lossy(),
            "rlmDepth": depth,
            "rlmMaxDepth": identity.rlm_max_depth,
        });
        // The create key: descriptor.rs derives the worker's launch env
        // from it, and the admission projects it onto the ledger edge. A
        // refinement child runs the agent engine: its kind rides the
        // runtime metadata alone.
        if kind == RlmSpawnKind::Decision {
            config["decisionChild"] = json!(true);
        }
        if let Some((provider, id)) = model.split_once('/') {
            config["provider"] = json!(provider);
            config["model"] = json!(id);
        } else {
            config["model"] = json!(model);
        }
        if let Some(thinking) = thinking {
            config["thinking"] = json!(thinking);
        }
        if let Some(effort) = subagent_effort {
            config["subagentEffort"] = json!(effort.wire_name());
        }
        if let Some(parent_file) = &identity.session_file {
            config["parentSessionPath"] = json!(parent_file);
        }
        if let Some(board_path) = self
            .board_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            config["boardPath"] = json!(board_path.to_string_lossy());
        }
        if let Some(request_id) = spawned_by_request_id {
            config["spawnedByRequestId"] = json!(request_id);
        }
        if let Some(script) = &identity.child_script {
            config["script"] = json!(script);
            // The scripted engine rides the identity down the recursion (TS
            // inherits the parent's sessionConfig, so harness children spawn
            // the same way).
            config["childScript"] = json!(script);
        }
        // Runtime metadata mirrors the TS subagent runtime identity.
        let runtime_metadata = runtime_metadata.map(|mut metadata| {
            if let Some(session_id) = &identity.session_id {
                metadata["parentSessionId"] = json!(session_id);
            }
            if let Some(parent_file) = &identity.session_file {
                metadata["parentSessionFile"] = json!(parent_file);
            }
            if let Some(prompt) =
                prompt.filter(|prompt| prompt.len() <= RUNTIME_METADATA_PROMPT_MAX)
            {
                metadata["prompt"] = json!(prompt);
            }
            // The resolved model rides the metadata so the supervisor's
            // display entry carries it for passive hydration.
            if let Some((provider, model_id)) = model.split_once('/') {
                metadata["model"] = json!({ "provider": provider, "modelId": model_id });
            }
            metadata
        });
        let create = DaemonCommand::Create {
            id: None,
            session_path: None,
            continue_recent: None,
            no_session: None,
            name: name.map(str::to_string),
            config: Some(config),
            // RLM children never report telemetry (the depth-0 gate installs
            // nothing); the worker's own opt-out stays process-level.
            telemetry_disabled: None,
            runtime_metadata,
            lifecycle: Some(DaemonSessionLifecycle::Resident),
            env: None,
            launch_env,
            rest: Map::default(),
        };
        let summary = self
            .command(&create, CREATE_TIMEOUT_MS)
            .await
            .with_context(|| format!("spawn RLM child session {child_id}"))?;
        let created = CreatedChild::from_summary(&summary, session_dir)?;
        Ok(created)
    }

    /// Create and promptly admit one child's task (the depth-0 resident
    /// session path: the prompt is part of the awaited admission).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn launch_child(
        &self,
        child_id: &str,
        name: Option<&str>,
        prompt: &str,
        depth: u32,
        model: &str,
        thinking: Option<&str>,
        subagent_effort: Option<pa_types::ai::SubagentEffort>,
        cwd: &str,
        session_dir: &Path,
        runtime_metadata: Option<Value>,
        identity: &ParentIdentity,
        launch_env: Option<std::collections::BTreeMap<String, String>>,
    ) -> Result<CreatedChild> {
        let created = self
            .create_child(
                child_id,
                name,
                None,
                depth,
                model,
                thinking,
                subagent_effort,
                RlmSpawnKind::Subagent,
                cwd,
                session_dir,
                /*spawned_by_request_id*/ None,
                runtime_metadata,
                identity,
                launch_env,
            )
            .await?;
        // A failed prompt tears the just-created session down (TS kills the
        // created session in the create-path catch block).
        if let Err(error) = self
            .prompt_child(&created.active_session_id, prompt, None)
            .await
        {
            let _ = self
                .kill_child(&created.active_session_id, ChildCloseReason::Killed)
                .await;
            return Err(error);
        }
        Ok(created)
    }

    /// Parse a created-session summary into its ids.
    fn created_summary_ids(summary: &Value) -> Result<CreatedSessionIds> {
        let active_session_id = summary
            .get("activeSessionId")
            .or_else(|| summary.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("supervisor returned a session summary without an id"))?;
        Ok(CreatedSessionIds {
            active_session_id: active_session_id.to_string(),
            session_id: summary
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_file: summary
                .get("sessionFile")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_name: summary
                .get("sessionName")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// Send one child-addressed daemon command and retry it ONCE by the
    /// child's durable selector when its routing id no longer resolves
    /// (the passivation-aware wake, TS's tier-2 revival — shared by the
    /// prompt and the parent-directed rename): the child's worker was
    /// idle-evicted, or a prior wake re-keyed the supervisor roster's
    /// child row to a fresh worker id, so the routing id the caller
    /// holds (the record's spawn-time active id) resolves nowhere. The
    /// retry addresses the child by its DURABLE selector (its session id
    /// — the session-file stem the supervisor's wake resolves through
    /// the spawn ledger, then the child id) — the daemon's wake arm
    /// launches a fresh worker over the child's session file and the
    /// command lands on the replay. `subject` renders the failure
    /// contexts; the retry's context appends the wake provenance. A
    /// non-miss failure and a child with no record keep the original
    /// error.
    pub(super) async fn command_with_durable_wake(
        &self,
        make_command: impl Fn(&str) -> DaemonCommand,
        active_session_id: &str,
        timeout_ms: u64,
        subject: &str,
    ) -> Result<()> {
        let command = make_command(active_session_id);
        match self.command(&command, timeout_ms).await {
            Ok(_) => Ok(()),
            Err(error) => {
                let rendered = format!("{error:#}");
                if !rendered.starts_with("Unknown active session:") {
                    return Err(error).with_context(|| subject.to_string());
                }
                let durable = self.durable_child_selector_for(active_session_id).await;
                let Some(durable) = durable else {
                    return Err(error).with_context(|| subject.to_string());
                };
                let retry = make_command(&durable);
                self.command(&retry, timeout_ms)
                    .await
                    .with_context(|| format!("{subject} (woken by {durable})"))?;
                Ok(())
            }
        }
    }

    /// The durable selector of the child whose routing id is
    /// `active_session_id`: the address that reaches a passivated child
    /// through the supervisor's ledger wake.
    async fn durable_child_selector_for(&self, active_session_id: &str) -> Option<String> {
        let children = self.children.lock().await;
        for record in children.iter() {
            let record = record.lock().await;
            if record.active_session_id == active_session_id {
                return Some(crate::rlm_children::durable_child_selector(
                    record.session_id.as_deref(),
                    &record.rlm_child_id,
                ));
            }
        }
        None
    }

    /// Prompt one child over the supervisor link (TS `promptAndWait`):
    /// `custom_message` replaces the persisted user row (TS
    /// `customMessage`).
    pub(super) async fn prompt_child(
        &self,
        active_session_id: &str,
        prompt: &str,
        custom_message: Option<&Value>,
    ) -> Result<()> {
        let make_command = |selector: &str| DaemonCommand::Prompt {
            id: None,
            active_session_id: selector.to_string(),
            message: prompt.to_string(),
            input: PromptInput {
                content: None,
                images: None,
                streaming_behavior: None,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: Some(json!("rpc")),
                agent_message_id: None,
                custom_message: custom_message.cloned(),
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: None,
            },
            rest: Map::default(),
        };
        self.command_with_durable_wake(
            make_command,
            active_session_id,
            PROMPT_TIMEOUT_MS,
            &format!("prompt RLM child session {active_session_id}"),
        )
        .await
    }

    pub(super) async fn kill_child(
        &self,
        active_session_id: &str,
        reason: ChildCloseReason,
    ) -> Result<()> {
        let mut rest = serde_json::Map::new();
        rest.insert("rlmParentOwnedKill".to_string(), json!(true));
        if let Some(marker) = reason.wire_marker() {
            rest.insert("rlmCloseReason".to_string(), json!(marker));
        }
        let command = DaemonCommand::Kill {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest,
        };
        self.command(&command, KILL_TIMEOUT_MS)
            .await
            .with_context(|| format!("kill RLM child session {active_session_id}"))?;
        Ok(())
    }

    /// The child's live session summary (`get_state`): the busy verdict,
    /// the note, and the tool count read one round trip.
    pub(super) async fn child_state(
        &self,
        active_session_id: &str,
        factory_task_observation: bool,
    ) -> Result<Value> {
        let mut rest = Map::default();
        if factory_task_observation {
            rest.insert("taskObservation".to_string(), json!("factory"));
        }
        let command = DaemonCommand::GetState {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest,
        };
        self.command(&command, STATE_TIMEOUT_MS).await
    }

    /// Whether the child worker still has work in flight (streaming,
    /// queued, or its own children still running - so a child stays
    /// running while any descendant does). `Err` means the child cannot be
    /// reached right now.
    pub(super) async fn child_busy(&self, record: &Arc<Mutex<ChildRecord>>) -> Result<bool> {
        let direct_observation = Arc::clone(&record.lock().await.direct_observation);
        let _direct = direct_observation.lock().await;
        self.child_busy_under_direct_lock(record).await
    }

    async fn child_busy_under_direct_lock(&self, record: &Arc<Mutex<ChildRecord>>) -> Result<bool> {
        let active_session_id = record.lock().await.active_session_id.clone();
        let request_order = self
            .observation_requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let state = self.child_state(&active_session_id, false).await?;
        self.observe_live_state(
            record,
            &state,
            request_order,
            ChildObservationSource::Direct,
        )
        .await;
        Ok(child_busy_flags(&state))
    }

    /// One `GetLastAssistantText` round trip: the raw text the roster
    /// preview and the collect envelope's binding lane both derive from
    /// (the preview compacts it; the binding lane caps it at
    /// [`ANSWER_TEXT_MAX_CHARS`] instead, so the whole fenced JSON a
    /// settle binds from survives).
    async fn child_answer_raw(&self, active_session_id: &str) -> Result<Option<String>> {
        let command = DaemonCommand::GetLastAssistantText {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        };
        let answer = self.command(&command, STATE_TIMEOUT_MS).await?;
        Ok(answer
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string))
    }

    /// The child's last assistant text: the live worker's answer, else the
    /// durable session file's last assistant row (the worker is gone).
    async fn last_assistant_text(
        &self,
        active_session_id: &str,
        session_file: Option<String>,
    ) -> Option<String> {
        let live = self
            .child_answer_raw(active_session_id)
            .await
            .ok()
            .flatten();
        if live.is_some() {
            return live;
        }
        let path = session_file.filter(|path| !path.is_empty())?;
        tokio::task::spawn_blocking(move || last_assistant_text_from_file(&path))
            .await
            .ok()
            .flatten()
    }

    /// Best-effort bounded wait for one child and its descendants to go
    /// idle. The wait is a
    /// snapshot helper, not a gate: its timeout is not an error, and the
    /// caller re-reads the child's state afterwards (TS collect: "a
    /// timeout returns current snapshots, never an error").
    pub(super) async fn wait_for_child(&self, active_session_id: &str, budget: Duration) {
        if budget.is_zero() {
            return;
        }
        // The child's own descendants keep it busy (`child_busy`), so the
        // wait holds until they settle too.
        let timeout_ms = budget.as_millis().min(u128::from(u64::MAX)) as u64;
        let command = DaemonCommand::WaitForIdle {
            id: None,
            active_session_id: active_session_id.to_string(),
            wait_for_rlm_quiescence: Some(true),
            timeout_ms: Some(timeout_ms),
            rest: Map::default(),
        };
        let _ = self
            .command(&command, timeout_ms.saturating_add(IDLE_WAIT_GRACE_MS))
            .await;
    }

    /// Refresh one record against its worker: settle a child whose worker ran out of work and
    /// capture its answer once; an unreachable child keeps its last known state. The same
    /// round trip observes the child's live note and tool count onto the record. Returns
    /// whether the child read busy.
    pub(super) async fn refresh_record(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        {
            let record = record.lock().await;
            if !record.run.prompt_admitted() {
                return false;
            }
        }
        let (direct_observation, recheck_idle, session_file, running, factory) = {
            let record = record.lock().await;
            (
                Arc::clone(&record.direct_observation),
                !record.run.funnel_fired()
                    || matches!(record.run.verdict(), Some(RunVerdict::Cancelled(_))),
                record.session_file.clone().filter(|path| !path.is_empty()),
                record.run.is_running(),
                record.factory,
            )
        };
        let state = {
            let _direct = direct_observation.lock().await;
            let active_session_id = record.lock().await.active_session_id.clone();
            let request_order = self
                .observation_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let state = self.child_state(&active_session_id, factory).await;
            if let Ok(state) = &state {
                self.observe_live_state(
                    record,
                    state,
                    request_order,
                    ChildObservationSource::Direct,
                )
                .await;
            }
            // The task-activity flag belongs to this same direct read: write
            // it while the direct-observation lock still serializes the
            // worker round trips, so a concurrent refresh cannot apply a
            // stale capture after a fresher one.
            if factory {
                record.lock().await.factory_task_busy =
                    state.as_ref().ok().and_then(factory_task_busy);
            }
            state
        };
        let busy = matches!(&state, Ok(state) if child_busy_flags(state));
        if busy || state.is_err() {
            return busy;
        }
        // Stability re-check of an idle read that can still end the run (a
        // verdict, or the watcher's settle tail): a prompt admitted to an
        // idle worker can read idle once between the admission and the turn
        // pop (the queue snapshot and the busy flag change under different
        // locks on the far side of a socket). A short grace closes that
        // window; a child that went busy again (a queued continuation) is
        // still running. A cancel stays re-checked after its funnel fired:
        // an abort that reached the idle worker before the task turn started
        // leaves the run going. An unreachable worker (an idle passivation,
        // a crash) does not undo the idle read.
        if recheck_idle {
            tokio::time::sleep(Duration::from_millis(WATCH_SETTLE_GRACE_MS)).await;
            let _direct = direct_observation.lock().await;
            if matches!(self.child_busy_under_direct_lock(record).await, Ok(true)) {
                // The busy re-check supersedes the idle read's task flag.
                if factory {
                    record.lock().await.factory_task_busy = Some(true);
                }
                return true;
            }
        }
        // Capture the answer before taking the record lock (the capture is
        // a link round trip): one fetch yields the raw text both lanes
        // derive from — the compact preview for the roster rows and the
        // full text for the collect envelope's binding lane. A worker that
        // left after the idle read (a crash, a passivation) answers from
        // its durable file.
        let active_session_id = record.lock().await.active_session_id.clone();
        let raw_answer = self
            .last_assistant_text(&active_session_id, session_file.clone())
            .await;
        // How the run's final turn ended (#3366): a run whose last model
        // call failed (a provider error, after its retries if it had any)
        // settles `error` with that text instead of a `done` with no
        // answer. The worker persists every row before it reads idle,
        // so its durable file holds the final turn; the read stays off
        // the async workers.
        let final_turn_error = match session_file.filter(|_| running) {
            Some(path) => tokio::task::spawn_blocking(move || final_turn_error_from_file(&path))
                .await
                .ok()
                .flatten(),
            None => None,
        }
        // A provider error can carry a whole raw response body (a gateway's
        // HTML error page); the text reaches the parent's context.
        .map(|error| compact_rlm_text(&error));
        let answer = raw_answer.as_deref().map(compact_rlm_text);
        let answer_text = raw_answer
            .as_deref()
            .map(|text| cap_text(text, ANSWER_TEXT_MAX_CHARS));
        let mut record = record.lock().await;
        // The verdict is one-shot, the answer capture is not: a first
        // capture can miss (the settle raced the worker's answer hand-off),
        // so every refresh fills a row that has no answer yet, and a
        // settled preview is never overwritten with a later miss.
        record.run.apply(RunEvent::IdleRead { final_turn_error });
        if (!record.answer_captured || record.answer_preview.is_none()) && answer.is_some() {
            record.answer_preview = answer;
            record.answer_text = answer_text;
            record.answer_captured = true;
        }
        false
    }

    /// Watch one admitted child until its run settles, then deliver the parent's terminal notice
    /// (the failure row or the no-reply notice) when the child has not replied since its task;
    /// the watcher stops as soon as the record is removed.
    pub(super) async fn watch_child_settle(&self, record: &Arc<Mutex<ChildRecord>>) {
        let mut unreachable_polls: u32 = 0;
        loop {
            // The parent closed with this child running: the child dies
            // with it and no notice is owed — end without polling it.
            if record.lock().await.retirement.closed_by_parent() {
                return;
            }
            let active_session_id = record.lock().await.active_session_id.clone();
            // One bounded idle-wait slice: a timeout while the child still
            // runs re-slices; a returned slice means the queue drained.
            self.wait_for_child(
                &active_session_id,
                Duration::from_millis(WATCH_WAIT_SLICE_MS),
            )
            .await;
            let busy = self.refresh_record(record).await;
            let settled = !record.lock().await.run.is_running();
            if settled {
                // A delete in flight (`retiring`) owns this run's terminal
                // edge: the watcher must not run the settle tail into the
                // delete's kill window. The tail would record nothing
                // (`record_child_return` holds the mark), deliver the
                // terminal notice and exit, so a failed kill would strand
                // a settled row with no watcher and no ledger line, and a
                // confirmed kill would race its cancel line with the
                // notice, the goal hook and the display flip. Park
                // instead: a failed kill clears the mark and the loop
                // settles the run normally, and a confirmed kill closes
                // the record (`closed_by_parent` ends the watch at the
                // loop top).
                if record.lock().await.retirement.retiring() {
                    tokio::time::sleep(Duration::from_millis(WATCH_POLL_INTERVAL_MS)).await;
                    continue;
                }
                // A registry-set `cancelled` (a user abort or a parent kill
                // in flight, `cancel_child_run`/`close_children_inner`) lands
                // before the run stops: keep watching until the child reads
                // idle (the cancel path owns the terminal handling).
                if busy {
                    continue;
                }
                // If `notify_child_terminated` already claimed terminal
                // ownership, exit cleanly without duplicating the settle tail.
                if record.lock().await.terminated_by_supervisor {
                    return;
                }
                // TS records the return before delivering the notice: the
                // pending edge must be on the parent's ledger before the
                // notice's follow-up turn mints its own request.
                self.record_child_return(record).await;
                self.emit_child_update(record).await;
                // Only a successful run completes the display (TS
                // `completeRlmSubagentRuntime`); a cancelled or failed run
                // stays `running`, which a restart relists as `error`. A
                // decision child never completes here: its spawn task is a
                // readiness handshake, not its run — the child is meant to
                // serve after the settle, and a completed display would
                // stop the update roster from reviving it.
                let completed = {
                    let record = record.lock().await;
                    (matches!(record.run.verdict(), Some(RunVerdict::Done))
                        && !record.decision_child)
                        .then(|| (record.session_dir.clone(), record.rlm_child_id.clone()))
                };
                if let Some((session_dir, child_id)) = completed {
                    if let Err(error) = tokio::task::spawn_blocking(move || {
                        let Some(mut display) =
                            crate::rlm_ledger::read_rlm_subagent_display(Path::new(&session_dir))
                        else {
                            return Ok(());
                        };
                        if display.child_id != child_id || display.status != "running" {
                            return Ok(());
                        }
                        display.status = "completed".to_string();
                        crate::rlm_ledger::write_rlm_subagent_display(&display).map(|_| ())
                    })
                    .await
                    .unwrap_or_else(|error| Err(anyhow!(error)))
                    {
                        eprintln!("pa-daemon: RLM child display completion failed: {error:#}");
                    }
                }
                self.deliver_settle_notice(record).await;
                // A settled child releases an owed goal continuation. A
                // refused abort can roll a cancelled run back to running
                // inside this tail: the live run keeps its watcher.
                if self.fire_settle_hook(record).await {
                    // The one-shot refinement child retires at its settle —
                    // the registry observed it, so it owns the teardown.
                    self.retire_refine_child_record(record).await;
                    return;
                }
                continue;
            }
            // Still running (a timed-out slice or a re-queued continuation):
            // re-check liveness so a dead worker cannot spin the watch.
            let busy = self.child_busy(record).await;
            if busy.is_ok() {
                unreachable_polls = 0;
            } else {
                unreachable_polls += 1;
                if unreachable_polls >= WATCH_MAX_UNREACHABLE_POLLS {
                    if self
                        .settle_failed(record, "Child worker unreachable".to_string())
                        .await
                    {
                        return;
                    }
                    // The claim lost to a verdict a reader's refresh landed
                    // after this pass's settle read (the worker answered
                    // idle, so the dead streak is broken): the settled
                    // branch owes that verdict its notice and funnel. With
                    // no verdict left, a cancel or a parent close owns the
                    // tail.
                    if record.lock().await.run.is_running() {
                        return;
                    }
                    unreachable_polls = 0;
                    continue;
                }
            }
            tokio::time::sleep(Duration::from_millis(WATCH_POLL_INTERVAL_MS)).await;
        }
    }

    /// Record a settled child's return in the parent's semantic-edge ledger
    /// (TS `recordChildReturned` at the run-settle sites): the child's last
    /// committed request, read from the child's own ledger file (the
    /// cross-process form of TS's in-process
    /// `child.semanticEdges.lastCommittedRequestId`). Only a `done` or
    /// `error` settle returns — a cancelled run never returns (it is the
    /// parent's action, so it records through
    /// [`Self::record_child_cancelled`] instead, nano-rlm #202) — and a
    /// delete in flight (`Retirement::retiring`) returns nothing either.
    /// A child without a durable session id, or a parent without a
    /// recorder, records nothing.
    async fn record_child_return(&self, record: &Arc<Mutex<ChildRecord>>) {
        let recorder = self
            .semantic_edges
            .lock()
            .expect("semantic edges lock")
            .clone();
        let Some(recorder) = recorder else {
            return;
        };
        let (child_session_id, child_dir) = {
            let mut record = record.lock().await;
            // A delete in flight owns this child's terminal edge: the
            // delete records a cancel line, so a watcher that wakes inside
            // the kill window must not append a clean return beside it.
            if record.return_recorded
                || record.retirement.retiring()
                || !matches!(
                    record.run.verdict(),
                    Some(RunVerdict::Done | RunVerdict::Error(_))
                )
            {
                return;
            }
            if record.session_id.is_some() {
                record.return_recorded = true;
            }
            (record.session_id.clone(), record.session_dir.clone())
        };
        let Some(child_session_id) = child_session_id else {
            return;
        };
        let ledger_path = pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
            Some(Path::new(&child_dir)),
            None,
        );
        // The file read stays off the async workers (the usage walk's
        // discipline).
        let last_committed = tokio::task::spawn_blocking(move || {
            ledger_path
                .as_deref()
                .and_then(pa_core::session_engine::semantic_edges::last_committed_request_id)
        })
        .await
        .ok()
        .flatten();
        recorder.record_child_returned(&child_session_id, last_committed);
    }

    /// Record a parent-cancelled child in the parent's semantic-edge
    /// ledger (nano-rlm #202's `recordSubagentCancel`): the cancel twin
    /// of a spawn — an action the PARENT took, anchored to the parent's
    /// in-flight (cancelling) request, never a passive child return.
    /// `reason` names the parent-side action (a delete, a user cancel,
    /// the session-kill close walk) on the line; a daemon lifecycle
    /// close never reaches here. A child without a durable session id,
    /// or a parent without a recorder, records nothing.
    pub(super) async fn record_child_cancelled(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        reason: ChildCancelledReason,
    ) {
        let recorder = self
            .semantic_edges
            .lock()
            .expect("semantic edges lock")
            .clone();
        let Some(recorder) = recorder else {
            return;
        };
        let child_session_id = record.lock().await.session_id.clone();
        let Some(child_session_id) = child_session_id else {
            return;
        };
        recorder.record_child_cancelled(&child_session_id, reason);
    }

    /// Deliver the settled child's terminal notice when it has not replied
    /// since its task: the failure row for a run whose final turn ended in
    /// an error, else the no-reply notice. A child that already replied
    /// gets neither (its answer is the parent's notice; the roster and
    /// collect still report the error). Exactly-once: the record's notice claim collapses the races between
    /// the watcher, a natural settle during `delete_subagent`, and the
    /// delete path itself.
    async fn deliver_settle_notice(&self, record: &Arc<Mutex<ChildRecord>>) {
        let message = {
            let mut record = record.lock().await;
            // A refinement child's end reaches its parent engine even when
            // it messaged the parent: its final message is the proposal.
            if record.run.is_running()
                || record.notice_delivered
                || (record.replied_since_task && !record.refine_child)
            {
                return;
            }
            record.notice_delivered = true;
            if let Some(RunVerdict::Error(Some(error))) = record.run.verdict() {
                create_rlm_child_failure_message(
                    &record.rlm_child_id,
                    &record.session_name,
                    error,
                    now_ms(),
                )
            } else {
                let notice = RlmChildTerminalNotice::CompletedWithoutReply {
                    child_id: record.rlm_child_id.clone(),
                    session_name: record.session_name.clone(),
                    last_assistant_text_preview: record.answer_preview.clone(),
                };
                create_rlm_child_terminal_notice(&notice, now_ms())
            }
        };
        self.deliver_terminal_notice(record, message).await;
    }

    /// Settle one child as failed (TS's thrown-run arm): the record
    /// settles `error` with its failure text and the parent receives the
    /// `rlm_child_failure` row — whether or not the child replied — then
    /// the settle funnel fires like TS's `finally` resume. Exactly-once:
    /// a child that already holds a verdict keeps it
    /// (`should_mark_error`; #3104's passivation semantics: a verdict a
    /// reader's refresh lands inside the unreachable give-up keeps
    /// standing, and the claim reports the loss so the watcher runs that
    /// verdict's settle tail). Returns whether this call claimed the
    /// settle.
    pub(super) async fn settle_failed(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        error: String,
    ) -> bool {
        // The exit capture (the M4 seam): a child that dies without
        // reporting still said something — the live worker's last
        // assistant text when it is still reachable, else the durable
        // session file's last assistant row. It lands on the record only
        // when no answer was captured, so a positive verdict's capture
        // stands and the round trip never runs when one does; the
        // parent-side reader (the factory's provisional answer) sees
        // what the child last said instead of a bare failure row.
        let live_or_file = {
            let record = record.lock().await;
            if record.answer_captured && record.answer_preview.is_some() {
                None
            } else {
                Some((
                    record.active_session_id.clone(),
                    record.session_file.clone(),
                ))
            }
        };
        let exit_text = match live_or_file {
            Some((active_session_id, session_file)) => {
                self.last_assistant_text(&active_session_id, session_file)
                    .await
            }
            None => None,
        };
        let message = {
            let mut record = record.lock().await;
            if !should_mark_error(&record) {
                return false;
            }
            record.notice_delivered = true;
            if let Some(text) = exit_text {
                if !record.answer_captured || record.answer_preview.is_none() {
                    record.answer_preview = Some(compact_rlm_text(&text));
                    record.answer_text = Some(cap_text(&text, ANSWER_TEXT_MAX_CHARS));
                    record.answer_captured = true;
                }
            }
            let message = create_rlm_child_failure_message(
                &record.rlm_child_id,
                &record.session_name,
                &error,
                now_ms(),
            );
            let error_for_disk = error.clone();
            record.run.apply(RunEvent::Failed(error));
            (
                message,
                record.session_dir.clone(),
                record.rlm_child_id.clone(),
                error_for_disk,
            )
        };
        let (message, session_dir, child_id, error_for_disk) = message;
        if !session_dir.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                crate::rlm_ledger::record_rlm_subagent_display_error(
                    Path::new(&session_dir),
                    &child_id,
                    &error_for_disk,
                    None,
                )
            })
            .await;
        }
        self.emit_child_update(record).await;
        // TS records a failed child's return too (`recordChildReturned` in
        // the thrown-run arm): a child that committed requests before
        // failing still returns them; a zero-commit child records nothing.
        self.record_child_return(record).await;
        self.deliver_terminal_notice(record, message).await;
        self.fire_settle_hook(record).await;
        self.retire_refine_child_record(record).await;
        true
    }

    /// Deliver one terminal notice into the parent session: the notice rides
    /// the supervisor's `follow_up` route as an injected custom turn (the
    /// row renders in the parent transcript and the turn runs on the
    /// notice content, the TS `followUp` notice action). The reserved
    /// custom kinds are daemon provenance, so the command carries the
    /// one-shot notice capability minted in this same worker process
    /// (`child_status_notices`): the parent's queue admission accepts a
    /// reserved-kind row exclusively with a live mint, and answers
    /// anything a caller sends — with or without a guessed nonce —
    /// loudly instead. A factory child's notice is dropped: the factory
    /// reads the settle through collect and posts its own milestones. A
    /// refinement child's terminal outcome goes to the engine's refine
    /// terminal hook instead: the child's end is its refinement's outcome,
    /// never a conversation turn.
    pub(super) async fn notify_child_terminated<F>(
        &self,
        child_id: &str,
        active_session_id: &str,
        session_name: &str,
        kind: &str,
        reason: &str,
        admit_notice: F,
    ) -> (bool, bool)
    where
        F: FnOnce(CustomMessage) -> bool,
    {
        let record = {
            let children = self.children.lock().await;
            let mut found = None;
            for candidate in children.iter() {
                let guard = candidate.lock().await;
                if (!child_id.is_empty() && guard.rlm_child_id == child_id)
                    || (!active_session_id.is_empty()
                        && guard.active_session_id == active_session_id)
                {
                    found = Some(Arc::clone(candidate));
                    break;
                }
            }
            found
        };
        let Some(record) = record else {
            return (false, false);
        };
        let (session_file_for_text, pre_session_dir, pre_child_id) = {
            let guard = record.lock().await;
            let file = if guard.answer_captured && guard.answer_preview.is_some() {
                None
            } else {
                guard.session_file.clone().filter(|path| !path.is_empty())
            };
            (file, guard.session_dir.clone(), guard.rlm_child_id.clone())
        };
        let exit_text = match session_file_for_text {
            Some(path) => tokio::task::spawn_blocking(move || last_assistant_text_from_file(&path))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        // Serialize with detached kickoff prompt admission (`rename_lock`) so a
        // deferred spawn kickoff cannot revive an externally terminated child.
        let rename_lock = record.lock().await.rename_lock.clone();
        let (claimed, session_dir, resolved_child_id, is_factory, is_refine, message) = {
            let _prompt_gate = rename_lock.lock().await;
            let mut guard = record.lock().await;
            if !should_mark_error(&guard)
                || guard.notice_delivered
                || guard.terminated_by_supervisor
            {
                (
                    false,
                    pre_session_dir,
                    pre_child_id,
                    guard.factory,
                    guard.refine_child,
                    None,
                )
            } else {
                guard.notice_delivered = true;
                guard.terminated_by_supervisor = true;
                if let Some(text) = exit_text {
                    if !guard.answer_captured || guard.answer_preview.is_none() {
                        guard.answer_preview = Some(compact_rlm_text(&text));
                        guard.answer_text = Some(cap_text(&text, ANSWER_TEXT_MAX_CHARS));
                        guard.answer_captured = true;
                    }
                }
                guard.run.apply(RunEvent::Failed(reason.to_string()));
                let effective_name = if guard.session_name.is_empty() {
                    session_name
                } else {
                    guard.session_name.as_str()
                };
                let message = if guard.factory || guard.refine_child {
                    None
                } else if kind == "exited" {
                    let notice = RlmChildTerminalNotice::Cancelled {
                        child_id: guard.rlm_child_id.clone(),
                        session_name: effective_name.to_string(),
                        reason: Some(reason.to_string()),
                    };
                    Some(create_rlm_child_terminal_notice(&notice, now_ms()))
                } else {
                    Some(create_rlm_child_failure_message(
                        &guard.rlm_child_id,
                        effective_name,
                        reason,
                        now_ms(),
                    ))
                };
                (
                    true,
                    guard.session_dir.clone(),
                    guard.rlm_child_id.clone(),
                    guard.factory,
                    guard.refine_child,
                    message,
                )
            }
        };
        if !claimed {
            if !session_dir.is_empty() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::rlm_ledger::clear_rlm_subagent_pending_parent_notice(
                        Path::new(&session_dir),
                        &resolved_child_id,
                    );
                })
                .await;
            }
            return (true, false);
        }
        // Mirror `watch_child_settle` ordering: record the return edge and
        // publish the roster update BEFORE admitting the parent notice (which
        // can wake an idle parent turn), and admit the notice BEFORE firing
        // the settle hook.
        self.record_child_return(&record).await;
        self.emit_child_update(&record).await;
        if is_refine && !is_factory {
            let _ = self.deliver_refine_outcome(&record).await;
        }
        let admitted = message.is_some_and(admit_notice);
        let keep_pending = !admitted && !is_factory && !is_refine;
        if !session_dir.is_empty() {
            let reason_owned = reason.to_string();
            let pending_kind = keep_pending.then(|| kind.to_string());
            let _ = tokio::task::spawn_blocking(move || {
                let _ = crate::rlm_ledger::record_rlm_subagent_display_error(
                    Path::new(&session_dir),
                    &resolved_child_id,
                    &reason_owned,
                    pending_kind.as_deref(),
                );
                if !keep_pending {
                    let _ = crate::rlm_ledger::clear_rlm_subagent_pending_parent_notice(
                        Path::new(&session_dir),
                        &resolved_child_id,
                    );
                }
            })
            .await;
        }
        self.fire_settle_hook(&record).await;
        self.settle_notify.notify_waiters();
        self.retire_refine_child_record(&record).await;
        (true, admitted)
    }

    pub(super) async fn deliver_terminal_notice(
        &self,
        record: &Arc<Mutex<ChildRecord>>,
        message: CustomMessage,
    ) {
        if record.lock().await.factory || self.deliver_refine_outcome(record).await {
            return;
        }
        let Some(content) = custom_message_text(&message) else {
            eprintln!("pa-daemon: RLM child notice carried no text content");
            return;
        };
        let wire = serde_json::to_value(pa_types::session::AgentMessage::Custom(message))
            .unwrap_or(Value::Null);
        let nonce = crate::child_status_notices::mint();
        let command = DaemonCommand::FollowUp {
            id: None,
            active_session_id: self.parent_active_session_id.clone(),
            message: content,
            input: PromptInput {
                content: None,
                images: None,
                streaming_behavior: None,
                queue_if_busy: None,
                expand_prompt_templates: None,
                source: None,
                agent_message_id: None,
                custom_message: Some(wire),
                queue_key: None,
                prefix_messages: None,
                admission_id: None,
                rlm_notice_nonce: Some(nonce),
            },
            rest: Map::default(),
        };
        if let Err(error) = self.command(&command, NOTICE_DELIVERY_TIMEOUT_MS).await {
            eprintln!(
                "pa-daemon: RLM child terminal notice was not delivered to the parent session: {error:#}"
            );
        }
    }

    /// Hand a refinement child's terminal outcome to the engine's refine
    /// terminal hook: a finished run's final message is its proposal, read
    /// whole (the record's answer text is capped for the roster and
    /// collect), and any other end fails the refinement with the run's
    /// reason. `false` for any other child.
    pub(super) async fn deliver_refine_outcome(&self, record: &Arc<Mutex<ChildRecord>>) -> bool {
        let (rlm_child_id, active_session_id, session_file, finished, error) = {
            let record = record.lock().await;
            if !record.refine_child {
                return false;
            }
            (
                record.rlm_child_id.clone(),
                record.active_session_id.clone(),
                record.session_file.clone(),
                matches!(record.run.verdict(), Some(RunVerdict::Done)),
                record.run.error().map(str::to_string),
            )
        };
        let outcome = if finished {
            let cut_off_at_output_limit = match session_file.as_ref() {
                Some(path) => {
                    let path = path.clone();
                    tokio::task::spawn_blocking(move || {
                        last_assistant_stopped_on_length_from_file(&path)
                    })
                    .await
                    .ok()
                    .unwrap_or(false)
                }
                None => false,
            };
            if cut_off_at_output_limit {
                RefineChildOutcome::Failed(Some(
                    "Refinement reply was cut off at its output limit before finishing."
                        .to_string(),
                ))
            } else {
                self.last_assistant_text(&active_session_id, session_file)
                    .await
                    .map_or(
                        RefineChildOutcome::Failed(None),
                        RefineChildOutcome::Answered,
                    )
            }
        } else {
            RefineChildOutcome::Failed(error)
        };
        let hook = self
            .refine_terminal_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(&rlm_child_id, outcome);
        }
        true
    }
}

/// Whether a child may still settle as an error (the failed task prompt's
/// or the unreachable give-up's claim): a parent-closed child, a noticed child, or an
/// ALREADY-SETTLED child keeps its POSITIVE verdict — its worker leaving
/// afterward (the idle passivation's graceful stop, a crash after
/// settle, or a give-up) is residency churn, not a settle verdict
/// change. The settle state is durable and the passive roster row
/// stays the representation.
pub(super) fn should_mark_error(state: &ChildRecord) -> bool {
    !(state.retirement.closed_by_parent() || state.notice_delivered || !state.run.is_running())
}

/// The child's last assistant text from its durable session file (the exit
/// capture's fallback when the worker is already gone): the file is the
/// record a worker replacement replays from, so its last assistant row is
/// the child's final say even after a crash. The newest non-empty text row
/// wins, read with the live worker's text rule; a file with no assistant
/// rows (the prompt arm's never-started turn) answers nothing.
pub(super) fn last_assistant_text_from_file(session_file: &str) -> Option<String> {
    let content = std::fs::read_to_string(session_file).ok()?;
    content.lines().rev().find_map(|line| {
        let row: Value = serde_json::from_str(line.trim()).ok()?;
        let message = row.get("message").filter(|_| row["type"] == "message")?;
        crate::types::non_empty_assistant_text(message)
    })
}

/// Whether the child's newest persisted assistant row stopped at the output limit.
pub(super) fn last_assistant_stopped_on_length_from_file(session_file: &str) -> bool {
    let Ok(content) = std::fs::read_to_string(session_file) else {
        return false;
    };
    content
        .lines()
        .rev()
        .find_map(|line| {
            let row: Value = serde_json::from_str(line.trim()).ok()?;
            let message = row.get("message").filter(|_| row["type"] == "message")?;
            (crate::types::message_role(message) == Some("assistant"))
                .then(|| message.get("stopReason").and_then(Value::as_str) == Some("length"))
        })
        .unwrap_or(false)
}

/// The error a child's final turn ended in, read from its durable session
/// file (#3366), scanning back from the newest row. A failed
/// `provider_retry_outcome` row (the retry episode's one durable outcome)
/// answers its text, and an assistant row that stopped on `error` answers
/// its error message. The scan answers `None` at the first other row that
/// bounds the final turn: any other message row (a successful or aborted
/// assistant reply, a tool result, a user prompt) or an `agent_message`
/// row (a task delivered after an older failure). A missing file answers
/// `None`. Non-message entries and other custom rows (notices, a recovered
/// retry's outcome) are skipped.
pub(super) fn final_turn_error_from_file(session_file: &str) -> Option<String> {
    use pa_types::session::{AgentMessage, FileEntry};
    let content = std::fs::read_to_string(session_file).ok()?;
    for line in content.lines().rev() {
        let Ok(entry) = serde_json::from_str::<FileEntry>(line.trim()) else {
            continue;
        };
        match entry {
            FileEntry::CustomMessage { payload, .. } => {
                if payload.custom_type
                    == pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE
                {
                    return None;
                }
                if payload.custom_type
                    != pa_core::session_engine::messages::PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE
                {
                    continue;
                }
                let failed = payload
                    .details
                    .as_ref()
                    .and_then(|details| details.get("success"))
                    .and_then(Value::as_bool)
                    == Some(false);
                if !failed {
                    continue;
                }
                // The outcome row always carries the exhausted-retry text.
                if let pa_types::ai::UserContent::Text(text) = payload.content {
                    return Some(text);
                }
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                if assistant.stop_reason != pa_types::ai::StopReason::Error {
                    return None;
                }
                let error = assistant
                    .error_message
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| "The final model call failed".to_string());
                return Some(format!("Error: {error}"));
            }
            FileEntry::Message { .. } => return None,
            FileEntry::Header { .. }
            | FileEntry::ToolStarted { .. }
            | FileEntry::ToolProgress { .. }
            | FileEntry::ThinkingLevelChange { .. }
            | FileEntry::ServiceTierChange { .. }
            | FileEntry::ModelChange { .. }
            | FileEntry::Compaction { .. }
            | FileEntry::BranchSummary { .. }
            | FileEntry::Custom { .. }
            | FileEntry::ChildUsageAttributed { .. }
            | FileEntry::Label { .. }
            | FileEntry::SessionInfo { .. }
            | FileEntry::SessionState { .. }
            | FileEntry::GitState { .. }
            | FileEntry::Unknown { .. } => {}
        }
    }
    None
}

/// The busy flags of one child `get_state` summary (streaming, its own
/// descendants, queued work in flight, or owed background completions — a
/// detached kernel cell and a queued completion both mean the child has
/// work that will still land, so an ordinary child must not settle while the
/// count is non-zero; the child's `waitForRlmQuiescence` wait holds on the
/// same count).
fn child_busy_flags(state: &Value) -> bool {
    let flag = |name: &str| state.get(name).and_then(Value::as_bool).unwrap_or(false);
    flag("isStreaming")
        || flag("hasRunningSubagents")
        || state
            .get("sessionActions")
            .and_then(|actions| actions.get("queuedCount"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
        || state
            .get("pendingBackgroundCompletions")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
}

#[cfg(test)]
mod background_busy_tests {
    use super::*;

    /// A detached cell (or a queued completion) keeps an ordinary child
    /// unsettled: the count is the only evidence that work will still land,
    /// and a child that settles without it reports done/no-reply while its
    /// cell still runs.
    #[test]
    fn a_child_with_owed_background_completions_is_not_idle() {
        assert!(child_busy_flags(
            &json!({ "pendingBackgroundCompletions": 1 })
        ));
        assert!(!child_busy_flags(
            &json!({ "pendingBackgroundCompletions": 0 })
        ));
        // A summary that predates the field keeps the old rules only.
        assert!(!child_busy_flags(&json!({})));
    }
}

/// Factory task observers require the opt-in field; absence cannot prove the
/// background lanes quiescent and therefore keeps that child unsettled. A
/// settled child that runs a follow-up turn (a `[bash-done]` notice, a
/// repair message) is task work too: its run never reopens.
fn factory_task_busy(state: &Value) -> Option<bool> {
    state
        .get("outstandingBackgroundJobs")
        .and_then(Value::as_u64)
        .map(|count| count > 0 || child_busy_flags(state))
}

#[cfg(test)]
pub(super) mod exit_capture_tests {
    use super::*;

    /// One serialized assistant row with the given text.
    fn assistant_row(text: &str) -> String {
        assistant_row_ending(text, pa_types::ai::StopReason::Stop, None)
    }

    /// One serialized assistant row with the given text, stop reason and
    /// error message (a failed model call's row).
    pub(crate) fn assistant_row_ending(
        text: &str,
        stop_reason: pa_types::ai::StopReason,
        error_message: Option<&str>,
    ) -> String {
        let message = pa_types::session::AgentMessage::Assistant(pa_types::ai::AssistantMessage {
            content: vec![pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                    rest: Map::default(),
                },
            )],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-1".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason,
            stop_reason_raw: None,
            error_message: error_message.map(str::to_string),
            timestamp: 2,
            rest: Map::default(),
        });
        let entry = pa_types::session::FileEntry::Message {
            message,
            base: pa_types::session::EntryBase {
                id: Some("row-1".to_string()),
                parent_id: None,
                timestamp: None,
                rest: Map::default(),
            },
        };
        serde_json::to_string(&entry).expect("serialize the assistant row")
    }

    /// The exit capture reads the child's last say from its durable file
    /// after the worker is gone: the newest non-empty assistant text wins.
    #[test]
    fn the_exit_capture_reader_takes_the_last_assistant_row() {
        let file = std::env::temp_dir().join(format!(
            "pa-rlm-exit-capture-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        let user_row = r#"{"type":"message","role":"user","content":"the task"}"#;
        // String content (the scripted engine's row shape) reads like blocks.
        let string_row =
            r#"{"type":"message","message":{"role":"assistant","content":"the final say"}}"#;
        let empty_assistant_row =
            r#"{"type":"message","message":{"role":"assistant","content":""}}"#;
        std::fs::write(
            &file,
            format!(
                "{user_row}\n{}\n{string_row}\n{empty_assistant_row}\n{{malformed trailing row\n",
                assistant_row("an earlier turn's say"),
            ),
        )
        .expect("write the session file");
        let text = last_assistant_text_from_file(&file.to_string_lossy())
            .expect("the last assistant row is readable");
        assert_eq!(text, "the final say");
        // A file with no assistant rows (the prompt arm's never-started
        // turn) answers nothing.
        let bare = std::env::temp_dir().join(format!(
            "pa-rlm-exit-capture-bare-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&bare, format!("{user_row}\n")).expect("write the bare file");
        assert_eq!(last_assistant_text_from_file(&bare.to_string_lossy()), None);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&bare);
    }

    #[test]
    fn length_stop_reader_checks_only_the_newest_assistant_row() {
        let length_file = std::env::temp_dir().join(format!(
            "pa-rlm-length-stop-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        let stop_row = r#"{"type":"message","message":{"role":"assistant","content":"ok","stopReason":"stop"}}"#;
        let length_row = r#"{"type":"message","message":{"role":"assistant","content":"partial","stopReason":"length"}}"#;
        let trailing_custom = r#"{"type":"custom_message","customType":"notice","content":"x"}"#;
        std::fs::write(
            &length_file,
            format!(
                "{stop_row}
{length_row}
{trailing_custom}
"
            ),
        )
        .expect("write length session file");
        assert!(last_assistant_stopped_on_length_from_file(
            &length_file.to_string_lossy()
        ));

        // A later clean stop clears the earlier length stop.
        std::fs::write(
            &length_file,
            format!(
                "{length_row}
{stop_row}
"
            ),
        )
        .expect("write clean-stop session file");
        assert!(!last_assistant_stopped_on_length_from_file(
            &length_file.to_string_lossy()
        ));

        let _ = std::fs::remove_file(&length_file);
        assert!(!last_assistant_stopped_on_length_from_file(
            &length_file.to_string_lossy()
        ));
    }

    /// The retry episode's durable outcome row, as the worker persists it.
    pub(crate) fn retry_outcome_row(success: bool) -> String {
        let outcome = pa_core::session_engine::messages::create_provider_retry_outcome_message(
            success,
            3,
            "429 Provider returned error",
        );
        let pa_types::ai::UserContent::Text(content) = outcome.content else {
            unreachable!("the outcome row carries text content");
        };
        json!({
            "type": "custom_message",
            "id": "row-outcome",
            "parentId": null,
            "customType": outcome.custom_type,
            "content": content,
            "display": true,
            "details": outcome.details,
        })
        .to_string()
    }

    /// A stored row of `kind` (`message` or `custom_message`) with `fields`,
    /// in the shape the session file holds.
    fn stored_row(kind: &str, fields: &Value) -> String {
        let mut row = json!({"type": kind, "id": "row-0", "parentId": null});
        row.as_object_mut()
            .expect("row object")
            .extend(fields.as_object().expect("fields object").clone());
        row.to_string()
    }

    /// A user prompt row.
    fn user_row(text: &str) -> String {
        stored_row(
            "message",
            &json!({"message": {"role": "user", "content": text, "timestamp": 1}}),
        )
    }

    /// An `rlm.spawn` task row: an `agent_message` custom row.
    fn task_row() -> String {
        stored_row(
            "custom_message",
            &json!({
                "customType": pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE,
                "content": "the task",
                "display": true,
                "details": {},
            }),
        )
    }

    fn final_turn_error_of(rows: &[String]) -> Option<String> {
        let file = std::env::temp_dir().join(format!(
            "pa-rlm-final-turn-{}.jsonl",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&file, format!("{}\n{}\n", task_row(), rows.join("\n")))
            .expect("write the session file");
        let error = final_turn_error_from_file(&file.to_string_lossy());
        let _ = std::fs::remove_file(&file);
        error
    }

    /// #3366: a run whose model calls all failed reads as failed, with the
    /// provider error text; a run whose last turn answered reads clean, and
    /// a failure older than a later turn-bounding row does not stand.
    #[test]
    fn the_final_turn_reader_reports_how_the_run_ended() {
        use pa_types::ai::StopReason;
        let failed_call =
            assistant_row_ending("", StopReason::Error, Some("429 Provider returned error"));
        let failed_run = [failed_call.clone(), retry_outcome_row(false)];
        let with_later = |later: String| {
            let mut rows = failed_run.to_vec();
            rows.push(later);
            final_turn_error_of(&rows)
        };
        assert_eq!(
            [
                final_turn_error_of(&failed_run),
                final_turn_error_of(std::slice::from_ref(&failed_call)),
                final_turn_error_of(&[assistant_row_ending("", StopReason::Aborted, None)]),
                // An earlier failure the run recovered from does not stand.
                final_turn_error_of(&[
                    failed_call.clone(),
                    retry_outcome_row(true),
                    assistant_row("the final say"),
                ]),
                final_turn_error_of(&[assistant_row("the final say"), retry_outcome_row(true)]),
                final_turn_error_of(&[]),
                // An older failure, then a later row that bounds the turn.
                with_later(user_row("try again")),
                with_later(task_row()),
                with_later(assistant_row("the final say")),
            ],
            [
                Some(
                    "\u{26a0} Error: Retry failed after 3 attempts: 429 Provider returned error"
                        .to_string()
                ),
                Some("Error: 429 Provider returned error".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ]
        );
        assert_eq!(
            final_turn_error_from_file("/nonexistent/pa-rlm-final-turn.jsonl"),
            None
        );
    }
}

#[cfg(all(test, unix))]
mod wait_for_child_budget_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn wait_for_child_sends_the_bounded_idle_slice() {
        let dir = tempfile::TempDir::new().expect("temporary directory");
        let socket = dir.path().join("sup.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("listener");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("link connection");
            let (reader, mut writer) = stream.into_split();
            writer
                .write_all(b"{\"type\":\"daemon_hello\",\"protocol\":{\"name\":\"prime-agent.daemon\",\"version\":7}}\n")
                .await
                .expect("hello");
            let mut lines = BufReader::new(reader);
            let mut line = String::new();
            lines.read_line(&mut line).await.expect("request line");
            let request: Value = serde_json::from_str(&line).expect("request JSON");
            let command = request["command"].clone();
            let reply = crate::protocol::response_line(&crate::protocol::response_success(
                request["id"].as_str(),
                "wait_for_idle",
                Some(json!({"timedOut": true})),
            ));
            writer
                .write_all(serde_json::to_string(&reply).unwrap().as_bytes())
                .await
                .expect("response");
            writer.write_all(b"\n").await.expect("response newline");
            command
        });
        let link = Arc::new(crate::supervisor_link::SupervisorLink::new(socket.clone()));
        let agent_dir = dir.path().join("agent");
        let sessions = crate::rlm_children::SupervisorChildSessions::new(
            link,
            agent_dir.clone(),
            "parent".to_string(),
            Arc::new(crate::model_allowlist::ModelRefusalTelemetry::new(
                agent_dir, true,
            )),
            String::new(),
        );
        sessions
            .inner
            .wait_for_child("child", Duration::from_millis(12_345))
            .await;
        let command = server.await.expect("server task");
        assert_eq!(
            command,
            json!({
                "type": "wait_for_idle",
                "activeSessionId": "child",
                "waitForRlmQuiescence": true,
                "timeoutMs": 12_345,
            }),
            "the worker request must carry the same bound as the link slice"
        );
    }
}
