//! The host adapter concern: the `RlmSubagentHost` wire surface
//! (`spawn`, `create_session`, `list_subagents`, `delete_subagent`,
//! `collect`, `rename`) over the supervisor's child-sessions registry,
//! with the spawn-admission helpers only this surface uses.
use pa_core::session_engine::rlm_host::RlmSpawnKind;

use super::retirement::{Retirement, RetirementEvent, RetirementIntent};
use super::run_state::{RunEvent, RunState};
use super::{
    assert_thinking_supported, bail, create_default_rlm_subagent_session_name, json, now_ms,
    resolve_child_cwd, resolve_child_model, rlm_child_label, rlm_depth_limit_error,
    spawn_name_unavailable_error, Arc, ChildCloseReason, ChildObservationSource, ChildRecord,
    Context, DaemonCommand, Duration, Instant, Mutex, Path, Result, RlmChildResult,
    RlmCreateSessionHandle, RlmCreateSessionRequest, RlmDeleteSubagentResult, RlmHostFuture,
    RlmSpawnHandle, RlmSpawnRequest, RlmSubagentEntry, RlmSubagentHost, SpawnNameReservationGuard,
    SupervisorChildSessions, SupervisorChildSessionsInner, Value, KILL_TIMEOUT_MS,
    RENAME_TIMEOUT_MS, STATE_TIMEOUT_MS,
};

#[derive(Clone, Copy)]
pub(super) enum PromptWait {
    Release,
    Admission,
}

impl PromptWait {
    fn satisfied(self, run: &RunState) -> bool {
        match self {
            Self::Release => run.prompt_released(),
            Self::Admission => run.prompt_admitted(),
        }
    }
}

pub(super) async fn wait_for_prompt_state(
    record: &Arc<Mutex<ChildRecord>>,
    wait_for: PromptWait,
    deadline: Option<Instant>,
) -> bool {
    loop {
        let signal = record.lock().await.run.notifier();
        let wake = signal.notified();
        tokio::pin!(wake);
        let _ = wake.as_mut().enable();
        {
            let record = record.lock().await;
            if wait_for.satisfied(&record.run) {
                return true;
            }
            let stopped = match wait_for {
                PromptWait::Release => false,
                PromptWait::Admission => {
                    !record.run.is_running()
                        || record.retirement.closed_by_parent()
                        || record.retirement.retiring()
                }
            };
            if stopped {
                return false;
            }
        }
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if tokio::time::timeout(remaining, wake).await.is_err() {
                return wait_for.satisfied(&record.lock().await.run);
            }
        } else {
            wake.await;
        }
    }
}

/// Resolve the child model with the daemon `allowedModels` allowlist enforced, refusing loudly with
/// the typed error and the `model refused` event; the settings read runs on the blocking pool.
async fn resolve_child_model_allowlisted(
    this: &SupervisorChildSessionsInner,
    reference: Option<&str>,
    surface: &'static str,
    target: &str,
) -> Result<String> {
    let identity = this.identity.lock().expect("identity lock").clone();
    let cwd = identity.cwd.clone().unwrap_or_else(|| "/".to_string());
    let load_cwd = cwd.clone();
    let agent_dir = this.agent_dir.clone();
    let allowlist = tokio::task::spawn_blocking(move || {
        crate::model_allowlist::load(Path::new(&load_cwd), &agent_dir)
    })
    .await
    .context("the allowlist load task join failed")?;
    match resolve_child_model(
        &this.agent_dir,
        reference,
        identity.model.as_deref(),
        target,
        &allowlist,
    ) {
        Ok(model) => Ok(model),
        Err(error) => {
            if let Some(refusal) = error.downcast_ref::<pa_core::models::ModelAllowlistRefusal>() {
                this.model_refusal_telemetry.note_refused(
                    surface,
                    &refusal.selector,
                    Path::new(&cwd),
                );
            }
            Err(error)
        }
    }
}

/// The `rlm.create_session` launch env (TS `createRlmRootSession`'s
/// minimal map: `collectDaemonLaunchEnv({ PATH })` plus the provider's
/// env API-key var plus `PRIME_TEAM_ID` for prime-inference), plus the
/// telemetry switch vars so the parent's opt-out carries over.
fn create_session_launch_env(
    model: &str,
    read_env: impl Fn(&str) -> Option<String>,
) -> std::collections::BTreeMap<String, String> {
    let mut env = std::collections::BTreeMap::new();
    for key in
        std::iter::once("PATH").chain(pa_core::session_engine::telemetry::TELEMETRY_SWITCH_VARS)
    {
        if let Some(value) = read_env(key) {
            env.insert(key.to_string(), value);
        }
    }
    let provider = model
        .split_once('/')
        .map_or(model, |(provider, _)| provider);
    if let Some(env_key) =
        pa_ai::env_api_keys::find_env_keys(provider).and_then(|keys| keys.first().cloned())
    {
        if let Some(value) = read_env(&env_key) {
            env.insert(env_key, value);
        }
    }
    if provider == "prime-inference" {
        if let Some(team) = read_env("PRIME_TEAM_ID") {
            env.insert("PRIME_TEAM_ID".to_string(), team);
        }
    }
    env
}

impl RlmSubagentHost for SupervisorChildSessions {
    fn spawn(&self, request: RlmSpawnRequest) -> RlmHostFuture<RlmSpawnHandle> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            if request.target == pa_core::kernel::rlm_runtime::RlmSpawnTarget::Sandbox {
                return spawn_bot(&this, request).await;
            }
            let identity = this.identity.lock().expect("identity lock").clone();
            // A refinement child spawns nothing: its children would be
            // ordinary sessions that can write the harness, and only the
            // refinement's parent commits harness edits.
            if identity.refine_child {
                bail!("A refinement child cannot spawn subagents; finish with the proposal as your final message.");
            }
            // The recursion budget bounds subagents only. A refinement
            // child is a one-shot refinement run owned by its parent, not a
            // worker of the tree: refusing it at the limit would lock
            // every depth-2 session (or any session with a lowered max
            // depth) out of `refine.run()` and the compaction-triggered
            // refinement, so the `refine_child` spawn never spends the budget.
            if request.kind != RlmSpawnKind::Refine && identity.rlm_depth >= identity.rlm_max_depth
            {
                bail!(rlm_depth_limit_error(
                    identity.rlm_depth,
                    identity.rlm_max_depth
                ));
            }
            let child_id = format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let name = request.name.clone().unwrap_or_else(|| {
                create_default_rlm_subagent_session_name(&request.prompt, &child_id)
            });
            // A requested name is reserved before the first await and held
            // until the admission settles, so parallel same-name spawns
            // cannot both register; a default name never reserves.
            let _reservation = request
                .name
                .is_some()
                .then(|| {
                    if !this.reserve_spawn_name(&name) {
                        return Err(spawn_name_unavailable_error(&name, identity.rlm_depth + 1));
                    }
                    Ok(SpawnNameReservationGuard {
                        inner: Arc::clone(&this),
                        name: name.clone(),
                    })
                })
                .transpose()?;
            let admission = async {
                this.assert_name_available(&name, identity.rlm_depth + 1)
                    .await?;
                assert_no_bot_named(&this, &identity, &name).await?;
                // The child's eventual working directory: the create
                // below runs it there, so the decision model resolves from
                // the same project-scoped settings the child's engine
                // reads (`SettingsManager::create(cwd, agent_dir)`), never
                // from the parent's cwd — the two can name different
                // `decisionModel` values.
                let cwd = resolve_child_cwd(
                    Path::new(identity.cwd.as_deref().unwrap_or("/")),
                    request.cwd.as_deref(),
                    "rlm.spawn",
                )?;
                // A decision child runs the settings decision model: the
                // spawn refuses with the same actionable message the
                // decision path serves while the setting is unset or
                // unresolvable, then resolves through the ordinary
                // child-model path so the allowlist still gates the selector.
                let model = match request.kind {
                    RlmSpawnKind::Decision => {
                        // The selector lookup loads settings synchronously
                        // (a lock with bounded retries), so it runs off the
                        // async executor — the same offload the allowlist
                        // loader below it makes.
                        let selector_cwd = cwd.clone();
                        let selector_agent_dir = this.agent_dir.clone();
                        let selector = tokio::task::spawn_blocking(move || {
                            pa_core::session_engine::decision_api::decision_model_selector(
                                &selector_cwd,
                                &selector_agent_dir,
                            )
                        })
                        .await
                        .context("the decision selector load task join failed")?
                        .map_err(anyhow::Error::msg)?;
                        resolve_child_model_allowlisted(&this, Some(&selector), "spawn", "subagent")
                            .await?
                    }
                    RlmSpawnKind::Subagent | RlmSpawnKind::Refine => {
                        resolve_child_model_allowlisted(
                            &this,
                            request.model.as_deref(),
                            "spawn",
                            "subagent",
                        )
                        .await?
                    }
                };
                assert_thinking_supported(&this.agent_dir, request.thinking.as_deref(), &model)?;
                let thinking = request.thinking.as_deref().or(identity.thinking.as_deref());
                // The child's effort: the spawn override, else the parent's
                // resolved effort stepped down one rung. Subagent spawns
                // only — a refine child never spawns (its engine refuses),
                // so the layer's fan-out instructions would only mislead it.
                let subagent_effort = (request.kind == RlmSpawnKind::Subagent)
                    .then(|| {
                        pa_types::ai::inherited_subagent_effort(
                            request.subagent_effort,
                            identity.subagent_effort,
                        )
                    })
                    .flatten();
                let child_dir = this.child_session_dir(&child_id, &identity)?;
                // Every spawned child — a decision child included —
                // presents the subagent runtime identity; the decision
                // flag rides the create command's `decisionChild` key
                // (the admission projects it onto the ledger edge).
                let mut runtime_metadata = json!({
                    // The refine child: its engine refuses harness writes and
                    // spawns, and its settle hands the proposal to the parent.
                    "kind": if request.kind == RlmSpawnKind::Refine { "refine" } else { "subagent" },
                    "rlmChildId": child_id,
                    "parentActiveSessionId": this.parent_active_session_id,
                    "rlmDepth": identity.rlm_depth + 1,
                    "createdAt": now_ms(),
                });
                // The admission's ledger spawn record reads the run tag back.
                if let Some(factory) = &request.factory {
                    runtime_metadata["factory"] = json!(factory);
                    // The child's create reads its output contract here,
                    // and a respawn replays it with the rest.
                    if let Some(contract) = &factory.contract {
                        runtime_metadata["factoryContract"] = contract.clone();
                    }
                }
                let created = this
                    .create_child(
                        &child_id,
                        Some(&name),
                        Some(&request.prompt),
                        identity.rlm_depth + 1,
                        &model,
                        thinking,
                        subagent_effort,
                        request.kind,
                        &cwd.to_string_lossy(),
                        &child_dir,
                        request.spawned_by_request_id.as_deref(),
                        Some(runtime_metadata),
                        &identity,
                        // TS runs `rlm.spawn` children in-process
                        // inside the parent worker, so they share its
                        // env; the Rust child is a separate worker
                        // process, so the spawn forwards the parent
                        // worker's env (filtered) instead.
                        Some(pa_types::daemon::launch_env::collect_process_launch_env()),
                    )
                    .await?;
                let record = ChildRecord {
                    rlm_child_id: child_id.clone(),
                    session_name: created.session_name.clone().unwrap_or_else(|| name.clone()),
                    active_session_id: created.active_session_id.clone(),
                    session_id: created.session_id.clone(),
                    session_dir: created.session_dir.clone(),
                    model: model.clone(),
                    label: rlm_child_label(&request.prompt),
                    started_at_ms: now_ms(),
                    run: RunState::held(),
                    decision_child: request.kind == RlmSpawnKind::Decision,
                    answer_preview: None,
                    answer_text: None,
                    answer_captured: false,
                    replied_since_task: false,
                    progress_note: None,
                    tool_use_count: None,
                    input_tokens: None,
                    output_tokens: None,
                    cost_usd: None,
                    live_observation: None,
                    direct_observation: Arc::new(Mutex::new(())),
                    notice_delivered: false,
                    factory: request.factory.is_some(),
                    factory_task_busy: None,
                    refine_child: request.kind == RlmSpawnKind::Refine,
                    retirement: Retirement::live(),
                    session_file: created.session_file.clone(),
                    last_emitted_status: None,
                    last_published_outcome: None,
                    outcome_publish_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                    rename_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                };
                let record = Arc::new(Mutex::new(record));
                this.children.lock().await.push(Arc::clone(&record));
                this.refresh_running().await;
                this.emit_child_update(&record).await;
                anyhow::Ok((record, created, model))
            }
            .await;
            let (record, created, model) = admission?;
            // The handle returns at registration. A positive collect can
            // release this child before the parent turn boundary.
            let watcher_this = Arc::clone(&this);
            let watcher_record = Arc::clone(&record);
            // TS `spawnMessage`: the kickoff rides prompt admission as
            // the parent's `agent_message` row, so the child renders a
            // parent message and the model reads the
            // "[task from parent]" label.
            let prompt = request.prompt.as_str();
            let kickoff_content = format!("[task from parent]\n\n{prompt}");
            let kickoff_row_id = format!(
                "{}{child_id}",
                pa_core::session_engine::agent_messaging::SPAWN_KICKOFF_ID_PREFIX
            );
            let mut parent_endpoint = json!({
                "activeSessionId": this.parent_active_session_id,
            });
            if let Some(session_id) = &identity.session_id {
                parent_endpoint["sessionId"] = json!(session_id);
            }
            if let Some(name) = this
                .parent_session_name
                .lock()
                .expect("parent session name lock")
                .clone()
            {
                parent_endpoint["sessionName"] = json!(name);
            }
            let kickoff_row =
                pa_core::session_engine::agent_messaging::create_agent_session_message_row(
                    &pa_core::session_engine::agent_messaging::AgentSessionMessageRowPayload {
                        id: &kickoff_row_id,
                        prompt: &kickoff_content,
                        message: prompt,
                        from: &parent_endpoint,
                        from_relationship: Some(
                            pa_core::session_engine::agent_messaging::AgentFamilyRelationship::Parent,
                        ),
                        // TS `spawnMessage` carries no `target`.
                        target: None,
                        timestamp: now_ms(),
                    },
                );
            let child_active_session_id = created.active_session_id.clone();
            let child_session_file = created.session_file.clone();
            let child_log_id = child_id.clone();
            // Capture the spawning turn before detaching. A normal mid-turn
            // spawn waits for this boundary, unless a positive collect releases
            // this child first. An idle parent has no turn to wait for. The
            // refinement child never waits on the turn: the parent engine
            // spawns it outside the model's turn (`/refine`, the boundary's
            // `refine.run`, the compact round). Its prompt instead stays held
            // until the parent records its flight and releases it
            // (`release_child_prompt`), so its settle always finds the flight.
            let refine_child = request.kind == RlmSpawnKind::Refine;
            let spawning_turn = if refine_child {
                None
            } else {
                let turn = *this.parent_turn.borrow();
                turn.running.then_some(turn.completed)
            };
            tokio::spawn(async move {
                if refine_child {
                    wait_for_prompt_state(&watcher_record, PromptWait::Release, None).await;
                } else if let Some(generation) = spawning_turn {
                    tokio::select! {
                        () = watcher_this.wait_turn_done(generation) => {}
                        _ = wait_for_prompt_state(
                            &watcher_record,
                            PromptWait::Release,
                            /*deadline*/ None,
                        ) => {}
                    }
                }
                // Share the rename/delete gate through prompt admission. A
                // delete that wins this gate must finish (or refuse its kill)
                // before a queued kickoff can reach the worker.
                let rename_lock = watcher_record.lock().await.rename_lock.clone();
                let prompt_guard = loop {
                    let signal = watcher_record.lock().await.run.notifier();
                    let wake = signal.notified();
                    tokio::pin!(wake);
                    let _ = wake.as_mut().enable();
                    let guard = rename_lock.lock().await;
                    let record = watcher_record.lock().await;
                    if record.retirement.closed_by_parent() {
                        return;
                    }
                    if !record.retirement.retiring() {
                        break guard;
                    }
                    // An interrupted delete still owns admission. A later
                    // refused kill wakes this sender and leaves it runnable.
                    drop(record);
                    drop(guard);
                    wake.await;
                };
                if let Err(error) = watcher_this
                    .prompt_child(
                        &child_active_session_id,
                        &kickoff_content,
                        Some(&kickoff_row),
                    )
                    .await
                {
                    // The route can fail ambiguously around a worker
                    // replacement. The durable session file arbitrates: a
                    // kickoff row in the file landed (re-sending would
                    // duplicate the first turn); one retry is safe.
                    let landed = session_file_carries_spawn_kickoff(
                        child_session_file.as_deref(),
                        &kickoff_row_id,
                    );
                    let retried = if landed {
                        Ok(())
                    } else {
                        watcher_this
                            .prompt_child(
                                &child_active_session_id,
                                &kickoff_content,
                                Some(&kickoff_row),
                            )
                            .await
                    };
                    if let Err(retry_error) = retried {
                        drop(prompt_guard);
                        eprintln!(
                            "pa-daemon: RLM child task prompt failed for {child_log_id}: {error:#}; retry failed: {retry_error:#}"
                        );
                        let _ = watcher_this
                            .kill_child(&child_active_session_id, ChildCloseReason::Killed)
                            .await;
                        watcher_this
                            .settle_failed(&watcher_record, format!("{retry_error:#}"))
                            .await;
                        return;
                    }
                }
                // The worker accepted the task: from here an idle read is a
                // finished run, never the pre-prompt idle worker.
                watcher_record
                    .lock()
                    .await
                    .run
                    .apply(RunEvent::PromptAdmitted);
                drop(prompt_guard);
                watcher_this.watch_child_settle(&watcher_record).await;
            });
            Ok(RlmSpawnHandle {
                rlm_child_id: child_id,
                name,
                session_dir: created.session_dir,
                model,
                notice: None,
            })
        })
    }

    fn create_session(
        &self,
        request: RlmCreateSessionRequest,
    ) -> RlmHostFuture<RlmCreateSessionHandle> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let identity = this.identity.lock().expect("identity lock").clone();
            if identity.rlm_depth != 0 {
                bail!("rlm.create_session is available only from a depth-0 session");
            }
            let model = resolve_child_model_allowlisted(
                &this,
                request.model.as_deref(),
                "create_session",
                "top-level session",
            )
            .await?;
            assert_thinking_supported(&this.agent_dir, request.thinking.as_deref(), &model)?;
            // A depth-0 resident session is created exactly like a client
            // `create`: the shared sessions dir and the requested cwd.
            let cwd = resolve_child_cwd(
                Path::new(identity.cwd.as_deref().unwrap_or("/")),
                request.cwd.as_deref(),
                "rlm.create_session",
            )?;
            let sessions_dir = crate::paths::sessions_dir(&this.agent_dir)?;
            std::fs::create_dir_all(&sessions_dir)
                .with_context(|| format!("create sessions dir {}", sessions_dir.display()))?;
            let thinking = request.thinking.as_deref().or(identity.thinking.as_deref());
            let created = this
                .launch_child(
                    "root",
                    request.name.as_deref(),
                    &request.prompt,
                    0,
                    &model,
                    thinking,
                    // A depth-0 resident session resolves its own effort:
                    // no inheritance, only the settings default.
                    None,
                    &cwd.to_string_lossy(),
                    &sessions_dir,
                    None,
                    &identity,
                    // The TS minimal map for a depth-0 root (the
                    // env-key heuristic is stated in the PR).
                    Some(create_session_launch_env(&model, |key| {
                        std::env::var(key).ok()
                    })),
                )
                .await?;
            // The TS create-path summary validation: a resident depth-0
            // session must never report another depth.
            if created.summary_rlm_depth.is_some_and(|depth| depth != 0) {
                bail!("Daemon supervisor returned an invalid depth-0 session summary");
            }
            Ok(RlmCreateSessionHandle {
                active_session_id: created.active_session_id.clone(),
                session_id: created
                    .session_id
                    .clone()
                    .unwrap_or_else(|| created.active_session_id.clone()),
                name: created
                    .session_name
                    .clone()
                    .unwrap_or_else(|| created.active_session_id.clone()),
                session_file: created.session_file.unwrap_or_default(),
                model,
            })
        })
    }

    fn active_subagent_count(&self) -> RlmHostFuture<usize> {
        let count = self.active_child_count();
        Box::pin(async move { Ok(count) })
    }

    fn list_subagents(&self) -> RlmHostFuture<Vec<RlmSubagentEntry>> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let records = this.children.lock().await.clone();
            // The children's live note and tool count join from the
            // supervisor's pushed roster: one in-memory read, never a busy
            // child worker round trip. A failed read keeps the last values
            // each record observed; the settle watcher owns worker refreshes.
            let request_order = this
                .observation_requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(peers) = this.child_roster_rows(&records).await {
                for record in &records {
                    let (rlm_child_id, active_session_id) = {
                        let record = record.lock().await;
                        (
                            record.rlm_child_id.clone(),
                            record.active_session_id.clone(),
                        )
                    };
                    let live = peers
                        .iter()
                        .find(|row| {
                            row.get("rlmChildId").and_then(Value::as_str)
                                == Some(rlm_child_id.as_str())
                        })
                        .or_else(|| {
                            peers.iter().find(|row| {
                                row.get("activeSessionId").and_then(Value::as_str)
                                    == Some(active_session_id.as_str())
                            })
                        });
                    if let Some(live) = live {
                        this.observe_live_state(
                            record,
                            live,
                            request_order,
                            ChildObservationSource::Roster,
                        )
                        .await;
                    }
                }
            }
            let mut entries = Vec::with_capacity(records.len());
            for record in &records {
                // A roster read is a snapshot: the rows serve the records'
                // last observed state without another round trip.
                let record = record.lock().await;
                entries.push(SupervisorChildSessions::entry(&record));
            }
            let identity = this.identity.lock().expect("identity lock").clone();
            entries.extend(owned_bots(&this, &identity).await.iter().map(bot_entry));
            Ok(entries)
        })
    }

    fn delete_subagent(&self, target: String) -> RlmHostFuture<RlmDeleteSubagentResult> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            // Selector errors surface unwrapped (the TS message is the
            // product surface); only the kill below gets a delete context.
            let record = match this.resolve_record(&target, "subagent").await {
                Ok(record) => record,
                Err(miss) => {
                    match owned_bot(&this, &target).await {
                        Ok(Some(bot)) => return delete_bot(&this, &bot).await,
                        Err(error) => return Err(error),
                        Ok(None) => {}
                    }
                    // Retirement is idempotent (the M5 class): a selector
                    // whose delete receipt already returned answers from
                    // the tombstone instead of erroring, so a re-delete of
                    // a settled child (an operator retire, the factory's
                    // cancel pass) never reports the slot as still held.
                    let matches = this
                        .deleted_children
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .values()
                        .filter(|deleted| deleted.matches(&target))
                        .cloned()
                        .collect::<Vec<_>>();
                    match matches.len() {
                        0 => return Err(miss),
                        1 => {
                            let deleted = &matches[0];
                            return Ok(RlmDeleteSubagentResult {
                                subagent: RlmSubagentEntry {
                                    rlm_child_id: deleted.rlm_child_id.clone(),
                                    active_session_id: Some(deleted.active_session_id.clone()),
                                    session_id: deleted.session_id.clone(),
                                    session_name: deleted.session_name.clone(),
                                    session_dir: deleted.session_dir.clone(),
                                    status: deleted.status,
                                    activity: None,
                                    tool_use_count: None,
                                    duration_ms: Some(
                                        now_ms().saturating_sub(deleted.started_at_ms),
                                    ),
                                    answer_preview: deleted.answer_preview.clone(),
                                    replied_since_task: None,
                                    progress_note: None,
                                    label: None,
                                    last_activity_at: Some(deleted.started_at_ms),
                                    activity_stale_ms: None,
                                },
                                outcome: Some("deleted"),
                            });
                        }
                        _ => bail!(
                            "RLM subagent selector \"{target}\" is ambiguous in the current parent session"
                        ),
                    }
                }
            };
            let rename_lock = record.lock().await.rename_lock.clone();
            let _rename_guard = rename_lock.lock().await;
            let already_terminated = record.lock().await.retirement.intent().is_some();
            let no_longer_matches = {
                let record = record.lock().await;
                (record.retirement.closed_by_parent() && !already_terminated)
                    || !record.matches(&target)
            };
            if no_longer_matches {
                bail!("No direct RLM subagent matches \"{target}\" in the current parent session");
            }
            let active_session_id = record.lock().await.active_session_id.clone();
            // Kill first: a failed kill keeps the child tracked; the
            // `rlmLedgerDelete` marker tells the supervisor this kill is a
            // delete, never a plain stop.
            let record_guard = record.lock().await;
            let command = DaemonCommand::Kill {
                id: None,
                active_session_id: active_session_id.clone(),
                rest: serde_json::Map::from_iter([
                    ("rlmLedgerDelete".to_string(), json!("user")),
                    ("rlmChildId".to_string(), json!(record_guard.rlm_child_id)),
                ]),
            };
            drop(record_guard);
            let was_running = {
                // A delete of a LIVE run must not let a settle watcher that
                // wakes inside the kill window append a clean
                // `child_returned` beside the cancel line. The gate is this
                // mark, not a fake settle: a fake settle would make the
                // watcher treat the live run as finished and exit, which a
                // failed kill would then strand (a live, unwatched child).
                // A settled child's delete records no cancel line, so it
                // leaves its return alone.
                let mut row = record.lock().await;
                let was_running = row.run.is_running();
                if was_running && row.retirement.apply(RetirementEvent::BeginDelete) {
                    row.run.notifier().notify_waiters();
                }
                was_running
            };
            if !already_terminated {
                if let Err(error) = this
                    .command(&command, KILL_TIMEOUT_MS)
                    .await
                    .with_context(|| format!("kill RLM child \"{target}\""))
                {
                    // The kill never landed: clear the mark so the
                    // still-live child stays watchable and a later cancel
                    // can still record the parent -> child edge.
                    let mut record = record.lock().await;
                    if record.retirement.apply(RetirementEvent::KillRefused) {
                        record.run.notifier().notify_waiters();
                    }
                    return Err(error);
                }
                record
                    .lock()
                    .await
                    .retirement
                    .apply(RetirementEvent::KillConfirmed(RetirementIntent::Delete {
                        was_running,
                    }));
            }
            this.finish_retirement(&record).await;
            let entry = {
                let record = record.lock().await;
                SupervisorChildSessions::entry(&record)
            };
            Ok(RlmDeleteSubagentResult {
                subagent: entry,
                outcome: Some("deleted"),
            })
        })
    }

    fn collect(
        &self,
        targets: Vec<String>,
        timeout_ms: u64,
        wait_any: bool,
    ) -> RlmHostFuture<Vec<RlmChildResult>> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            // Resolve targets outside the registry lock: `resolve_record`
            // takes it too, and the tokio mutex is not re-entrant.
            let mut records: Vec<Arc<Mutex<ChildRecord>>> = if targets.is_empty() {
                this.children.lock().await.clone()
            } else {
                Vec::with_capacity(targets.len())
            };
            // A target whose delete receipt already returned resolves
            // immediately to its settled cancelled envelope; unknown
            // selectors keep erroring (a respawned freed name wins first).
            let mut deleted_results: Vec<RlmChildResult> = Vec::new();
            let identity = this.identity.lock().expect("identity lock").clone();
            let mut bots: Vec<Value> = if targets.is_empty() {
                owned_bots(&this, &identity).await
            } else {
                Vec::new()
            };
            for target in &targets {
                let record = match this.resolve_record(target, "child").await {
                    Ok(record) => record,
                    Err(miss) => {
                        match owned_bot(&this, target).await {
                            Ok(Some(bot)) => {
                                bots.push(bot);
                                continue;
                            }
                            Err(error) => return Err(error),
                            Ok(None) => {}
                        }
                        let matches = this
                            .deleted_children
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .values()
                            .filter(|deleted| deleted.matches(target))
                            .cloned()
                            .collect::<Vec<_>>();
                        match matches.len() {
                            0 => return Err(miss),
                            1 => deleted_results
                                .push(SupervisorChildSessions::deleted_collect_result(&matches[0])),
                            _ => bail!(
                                "RLM child selector \"{target}\" is ambiguous in the current parent session"
                            ),
                        }
                        continue;
                    }
                };
                records.push(record);
            }
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            if timeout_ms > 0 {
                // Resolve every selector before this point, then release the
                // selected live prompts as one batch before waiting on a child.
                for record in &records {
                    let mut record = record.lock().await;
                    if record.run.is_running()
                        && !record.retirement.closed_by_parent()
                        && !record.retirement.retiring()
                    {
                        record.run.apply(RunEvent::ReleasePrompt);
                    }
                }
            }
            let mut results = Vec::with_capacity(records.len());
            if wait_any && timeout_ms > 0 {
                // Nothing selected can ever settle: the selected set is
                // fixed at entry (a later spawn cannot join it), so an
                // empty selection answers its empty snapshot at once
                // instead of parking on the settle barrier for the whole
                // timeout.
                if records.is_empty() && deleted_results.is_empty() && bots.is_empty() {
                    return Ok(Vec::new());
                }
                // The first settlement wins: every admitted child already
                // has a settle watcher (`watch_child_settle` in
                // lifecycle.rs) that refreshes the worker, applies the
                // settle, and fires `settle_notify`, so this loop only
                // parks on the barrier and re-checks the cached
                // settlement — it never polls the workers itself. The
                // barrier arms BEFORE each re-check, so a settlement
                // landing mid-recheck still wakes the parked wait. A row
                // whose settle raced the answer capture answers with its
                // cached snapshot; a later collect re-reads the answer
                // (the wait-for-all path refreshes every record).
                let settle_deadline = tokio::time::Instant::from_std(deadline);
                // Only local children settle through the barrier; a
                // bots-only selection polls its bots below instead.
                while !records.is_empty()
                    && !any_selected_settled(&records, deleted_results.len()).await
                {
                    let notified = this.settle_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if any_selected_settled(&records, deleted_results.len()).await {
                        break;
                    }
                    if settle_deadline <= tokio::time::Instant::now() {
                        break;
                    }
                    let _ = tokio::time::timeout_at(settle_deadline, notified.as_mut()).await;
                }
                // Read the tree's swarm board once after waiting so any posts
                // or votes written during the wait are attributed accurately.
                let board_counts = this.board_contributions().await;
                let board_posts = |record: &ChildRecord| {
                    board_counts
                        .as_ref()
                        .zip(record.session_id.as_deref())
                        .map(|(counts, session_id)| counts.get(session_id).copied().unwrap_or(0))
                };
                for record in &records {
                    let result = {
                        let record = record.lock().await;
                        SupervisorChildSessions::collect_result(&record, board_posts(&record))
                    };
                    results.push(result);
                }
            } else {
                for record in &records {
                    let admission_ready = timeout_ms == 0
                        || wait_for_prompt_state(record, PromptWait::Admission, Some(deadline))
                            .await;
                    if admission_ready {
                        this.refresh_record(record).await;
                        let still_running = record.lock().await.run.is_running();
                        if still_running {
                            // Wait inside the shared budget, then re-read the child:
                            // a timeout yields the current snapshot, never an error.
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            let active_session_id = record.lock().await.active_session_id.clone();
                            this.wait_for_child(&active_session_id, remaining).await;
                            this.refresh_record(record).await;
                        }
                    }
                }
                let board_counts = this.board_contributions().await;
                let board_posts = |record: &ChildRecord| {
                    board_counts
                        .as_ref()
                        .zip(record.session_id.as_deref())
                        .map(|(counts, session_id)| counts.get(session_id).copied().unwrap_or(0))
                };
                for record in &records {
                    let result = {
                        let record = record.lock().await;
                        SupervisorChildSessions::collect_result(&record, board_posts(&record))
                    };
                    results.push(result);
                }
            }
            // A bot has no completion event: re-read the selected bots after
            // the local waits, and poll the running ones inside the budget.
            if timeout_ms > 0 && !bots.is_empty() {
                let mut poll = BOT_COLLECT_POLL_MIN;
                loop {
                    refresh_bots(&this, &identity, &mut bots).await;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero()
                        || bots.iter().all(|bot| bot_result(bot).settled)
                        // In wait_any mode the first settlement wins: a
                        // settled bot answers at once, and a settled local
                        // child (the barrier above already fired) ends the
                        // bot polling too.
                        || (wait_any
                            && (bots.iter().any(|bot| bot_result(bot).settled)
                                || !records.is_empty()))
                    {
                        break;
                    }
                    tokio::time::sleep(remaining.min(poll)).await;
                    poll = (poll * 2).min(BOT_COLLECT_POLL_MAX);
                }
            }
            // Live entries first, the deleted generations' envelopes after,
            // the bots' snapshots last.
            results.extend(deleted_results);
            let deleted_children = this
                .deleted_children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            results.extend(bots.iter().map(|bot| {
                let bot_id = bot.get("botId").and_then(Value::as_str).unwrap_or_default();
                match deleted_children
                    .values()
                    .find(|deleted| deleted.matches(bot_id))
                {
                    Some(deleted) => SupervisorChildSessions::deleted_collect_result(deleted),
                    None => bot_result(bot),
                }
            }));
            drop(deleted_children);
            Ok(results)
        })
    }

    fn rename(&self, name: String, session_id: Option<String>) -> RlmHostFuture<String> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            // Resolve the target: the caller's own session (an absent
            // session id, its live active id, or its durable session id),
            // or one direct child by rlm child id, active id, or durable
            // session id ONLY — a child NAME never selects a rename
            // target (TS `renameAgentFamilySession`).
            let identity = this.identity.lock().expect("identity lock").clone();
            let self_target = match &session_id {
                None => true,
                Some(target) => {
                    target == &this.parent_active_session_id
                        || identity.session_id.as_deref() == Some(target.as_str())
                }
            };
            let (active_session_id, record) = if self_target {
                (this.parent_active_session_id.clone(), None)
            } else {
                let target = session_id.clone().unwrap_or_default();
                let mut by_ids = None;
                let mut by_name = false;
                {
                    let children = this.children.lock().await;
                    for candidate in children.iter() {
                        let record = candidate.lock().await;
                        if record.matches_id(&target) {
                            by_ids = Some(Arc::clone(candidate));
                            break;
                        }
                        if record.session_name == target {
                            by_name = true;
                        }
                    }
                }
                match by_ids {
                    Some(record) => {
                        let active_session_id = record.lock().await.active_session_id.clone();
                        (active_session_id, Some(record))
                    }
                    None if by_name => bail!(
                        "rlm.rename session_id \"{target}\" must be the full session id or a child handle, not a session name or id suffix"
                    ),
                    None => bail!(
                        "rlm.rename can only rename the current session or one of its direct children"
                    ),
                }
            };
            // Serialize the daemon command and parent-side record update
            // against another rename or delete of this child.
            let rename_lock = if let Some(record) = &record {
                Some(record.lock().await.rename_lock.clone())
            } else {
                None
            };
            let _rename_guard = if let Some(lock) = &rename_lock {
                Some(lock.lock().await)
            } else {
                None
            };
            if let Some(record) = &record {
                if record.lock().await.retirement.closed_by_parent() {
                    bail!(
                        "rlm.rename can only rename the current session or one of its direct children"
                    );
                }
            }
            // The rename itself is daemon-owned: the supervisor's live
            // rename route reserves the name, asserts sibling uniqueness
            // across the family, and appends the child's RLM ledger
            // rename. `renamedBy: parent` marks the parent-directed
            // rename so the renamed session's transcript notice names it.
            // The child may be passivated — or a prior wake may have
            // re-keyed its roster row past the record's spawn-time id —
            // so the rename rides the same durable-selector wake retry
            // the child prompts use (the record keeps the spawn-time
            // routing id; only its durable session id still names a
            // passivated child).
            let renamed_by = record.as_ref().map(|_| {
                pa_core::session_engine::agent_messaging::AgentFamilyRelationship::Parent
                    .as_str()
                    .to_string()
            });
            let make_command = |selector: &str| DaemonCommand::Rename {
                id: None,
                active_session_id: selector.to_string(),
                name: name.clone(),
                renamed_by: renamed_by.clone(),
                rest: serde_json::Map::default(),
            };
            this.command_with_durable_wake(
                make_command,
                &active_session_id,
                RENAME_TIMEOUT_MS,
                &format!("rename session \"{active_session_id}\""),
            )
            .await?;
            // A parent-directed rename updates the parent-side record so
            // the roster row, collect/delete selectors, and the parent's
            // name-availability check all stop matching the old name.
            if let Some(record) = record {
                record.lock().await.session_name = name.clone();
            }
            Ok(name)
        })
    }

    /// The session's own worker answers, image payloads left out.
    fn session_messages(&self, start: i64, limit: u64, roles: Vec<String>) -> RlmHostFuture<Value> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move {
            let command = DaemonCommand::GetSessionMessages {
                id: None,
                active_session_id: this.parent_active_session_id.clone(),
                start,
                limit,
                roles,
                session_file: None,
                rest: serde_json::Map::default(),
            };
            this.command(&command, STATE_TIMEOUT_MS).await
        })
    }
    fn pull_bot_files(
        &self,
        bot: String,
        path: String,
        dest: String,
    ) -> RlmHostFuture<Vec<String>> {
        let this = Arc::clone(&self.inner);
        Box::pin(async move { pull_bot_files(&this, &bot, &path, &dest).await })
    }
}

/// Whether the child's durable session file already carries the spawn
/// kickoff row (`agent_message` custom row with `details.id` =
/// `spawn:<child id>`). The session file is the record a worker
/// replacement replays from, so it arbitrates an ambiguous prompt-route
/// failure: a row in the file was durably processed by the dead worker (a
/// re-send would duplicate the first turn), a missing row provably never
/// landed.
fn session_file_carries_spawn_kickoff(session_file: Option<&str>, spawn_row_id: &str) -> bool {
    let Some(path) = session_file.filter(|path| !path.is_empty()) else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|entry| {
            entry.get("type").and_then(Value::as_str) == Some("custom_message")
                && entry.get("customType").and_then(Value::as_str)
                    == Some(pa_core::session_engine::agent_messaging::AGENT_MESSAGE_CUSTOM_TYPE)
                && entry.pointer("/details/id").and_then(Value::as_str) == Some(spawn_row_id)
        })
}

/// Whether any selected collect target is settled: a deleted
/// generation's tombstone, or a live child whose settle verdict landed.
async fn any_selected_settled(records: &[Arc<Mutex<ChildRecord>>], deleted: usize) -> bool {
    if deleted > 0 {
        return true;
    }
    for record in records {
        if !record.lock().await.run.is_running() {
            return true;
        }
    }
    false
}

/// A waiting `rlm.collect` re-reads a running bot after this, doubling up
/// to [`BOT_COLLECT_POLL_MAX`].
const BOT_COLLECT_POLL_MIN: Duration = Duration::from_secs(1);
const BOT_COLLECT_POLL_MAX: Duration = Duration::from_secs(10);
/// Budget for `spawn_bot` and `delete_bot`, past the supervisor's own
/// deadline, so the worker never gives up first.
const BOT_COMMAND_TIMEOUT: Duration = Duration::from_mins(15);

/// `rlm.spawn(target="sandbox")`: a bot. The worker checks the name and
/// the model; the supervisor gates on `bots.enabled`, provisions, and
/// hands the bot its prompt. A bot is never run locally instead.
async fn spawn_bot(
    this: &Arc<SupervisorChildSessionsInner>,
    request: RlmSpawnRequest,
) -> Result<RlmSpawnHandle> {
    let identity = this.identity.lock().expect("identity lock").clone();
    if identity.rlm_depth >= identity.rlm_max_depth {
        bail!(rlm_depth_limit_error(
            identity.rlm_depth,
            identity.rlm_max_depth
        ));
    }
    if request.cwd.is_some() {
        bail!("rlm.spawn cwd is not supported for a sandbox target: a bot has no local directory");
    }
    if request.factory.is_some() {
        bail!("a factory state cannot spawn a sandbox target: the factory ledger tracks local children only");
    }
    let Some(owner_session_id) = identity.session_id.clone() else {
        bail!("rlm.spawn target \"sandbox\" needs a saved parent session");
    };
    let bot_id_hint = format!("bot-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let name = request
        .name
        .clone()
        .unwrap_or_else(|| create_default_rlm_subagent_session_name(&request.prompt, &bot_id_hint));
    if !this.reserve_spawn_name(&name) {
        return Err(spawn_name_unavailable_error(&name, identity.rlm_depth + 1));
    }
    let _reservation = SpawnNameReservationGuard {
        inner: Arc::clone(this),
        name: name.clone(),
    };
    this.assert_name_available(&name, identity.rlm_depth + 1)
        .await?;
    let mut model =
        resolve_child_model_allowlisted(this, request.model.as_deref(), "spawn", "subagent")
            .await?;
    let mut notice = None;
    if request.model.is_none() {
        let provider = model
            .split_once('/')
            .map_or("", |(provider, _)| provider)
            .to_string();
        let agent_dir = this.agent_dir.clone();
        let fall_back = tokio::task::spawn_blocking(move || {
            let login_injected = crate::bots::logins::LOGIN_PROVIDERS.contains(&provider.as_str())
                && pa_core::settings::SettingsManager::create(&agent_dir, &agent_dir)
                    .get_bots_inject(&provider);
            crate::bots::credentials::use_prime_inference_instead(
                &mut pa_core::auth::AuthStorage::create(&agent_dir),
                &provider,
                login_injected,
            )
        })
        .await
        .context("the auth read task join failed")?;
        if fall_back {
            let selector = format!(
                "{}/{}",
                pa_core::auth::PRIME_INFERENCE_PROVIDER_ID,
                pa_core::models::PRIME_INFERENCE_DEFAULT_MODEL_ID
            );
            if let Ok(fallback) =
                resolve_child_model_allowlisted(this, Some(&selector), "spawn", "subagent").await
            {
                notice = Some(format!(
                    "The bot runs on {fallback}: the inherited {model} uses a login that \
                     bots.inject turns off. Pass model= to choose another model."
                ));
                model = fallback;
            }
        }
    }
    assert_thinking_supported(&this.agent_dir, request.thinking.as_deref(), &model)?;
    let thinking = request.thinking.as_deref().or(identity.thinking.as_deref());
    let bot = this
        .link
        .request_success(
            json!({
                "type": "spawn_bot",
                "name": name,
                "ownerSessionId": owner_session_id,
                "model": model,
                "thinking": thinking,
                "prompt": request.prompt,
                "github": request.github,
                "bots": request.bots,
                "cpu": request.cpu,
                "memoryGb": request.memory_gb,
                // The bot is a root in its own daemon: its subtree gets
                // only the depth left below it.
                "rlmMaxDepth": identity.rlm_max_depth.saturating_sub(identity.rlm_depth + 1),
            }),
            BOT_COMMAND_TIMEOUT,
        )
        .await?;
    let bot_id = bot
        .get("botId")
        .and_then(Value::as_str)
        .context("spawn_bot returned no bot id")?
        .to_string();
    Ok(RlmSpawnHandle {
        session_dir: bot_session_dir(&bot_id),
        rlm_child_id: bot_id,
        name,
        model,
        notice,
    })
}

/// A bot's `session_dir`: it has no local session directory.
fn bot_session_dir(bot_id: &str) -> String {
    format!("bot://{bot_id}")
}

/// The bots this session owns, as `list_bots` rows. A session with no
/// saved id owns none, and an unavailable bot list reads as empty: bots
/// never block the local child surface.
async fn owned_bots(
    this: &SupervisorChildSessionsInner,
    identity: &super::ParentIdentity,
) -> Vec<Value> {
    crate::agent_messaging::owned_bot_rows(&this.link, identity.session_id.as_deref()).await
}

/// The owned bot `selector` names: its id first, else its name when
/// exactly one bot carries it. A name two bots share is an error, not a
/// silent pick of whichever row listed first.
async fn owned_bot(
    this: &SupervisorChildSessionsInner,
    selector: &str,
) -> anyhow::Result<Option<Value>> {
    let identity = this.identity.lock().expect("identity lock").clone();
    let bots = owned_bots(this, &identity).await;
    if let Some(bot) = bots
        .iter()
        .find(|bot| bot.get("botId").and_then(Value::as_str) == Some(selector))
    {
        return Ok(Some(bot.clone()));
    }
    let named: Vec<&Value> = bots
        .iter()
        .filter(|bot| bot.get("name").and_then(Value::as_str) == Some(selector))
        .collect();
    match named.as_slice() {
        [only] => Ok(Some((*only).clone())),
        [] => Ok(None),
        _ => anyhow::bail!(
            "{ } bots are named \"{selector}\"; use the bot id",
            named.len()
        ),
    }
}

/// Refresh the selected bot rows against the live bot list; a failed read
/// keeps the last snapshots, and a bot gone from a successful read was
/// deleted — here, or by the TUI, the CLI, or another session. A read
/// from no registry (`registry: false`) keeps them too: its empty list
/// is a lost registry, not the children's absence.
async fn refresh_bots(
    this: &Arc<SupervisorChildSessionsInner>,
    identity: &super::ParentIdentity,
    bots: &mut [Value],
) {
    // A failed read keeps the last snapshots.
    let Ok(fresh) =
        crate::agent_messaging::read_owned_bot_list(&this.link, identity.session_id.as_deref())
            .await
    else {
        return;
    };
    // No registry answered: the children are not known to be gone, so
    // the empty list settles nothing.
    if !fresh.registry {
        return;
    }
    for bot in bots.iter_mut() {
        match fresh
            .bots
            .iter()
            .find(|row| row.get("botId") == bot.get("botId"))
        {
            Some(row) => bot.clone_from(row),
            // A bot gone from a successful read was deleted: here, or
            // by the TUI, the CLI, or another session.
            None => bot["status"] = json!("deleted"),
        }
    }
}

/// A local spawn may not take a bot's name: both answer to it.
async fn assert_no_bot_named(
    this: &SupervisorChildSessionsInner,
    identity: &super::ParentIdentity,
    name: &str,
) -> Result<()> {
    if owned_bots(this, identity)
        .await
        .iter()
        .any(|bot| bot.get("name").and_then(Value::as_str) == Some(name))
    {
        return Err(spawn_name_unavailable_error(name, identity.rlm_depth + 1));
    }
    Ok(())
}

async fn delete_bot(
    this: &SupervisorChildSessionsInner,
    bot: &Value,
) -> Result<RlmDeleteSubagentResult> {
    let identity = this.identity.lock().expect("identity lock").clone();
    let deleted = this
        .link
        .request_success(
            json!({
                "type": "delete_bot",
                "botId": bot.get("botId").and_then(Value::as_str).unwrap_or_default(),
                "ownerSessionId": identity.session_id.unwrap_or_default(),
            }),
            BOT_COMMAND_TIMEOUT,
        )
        .await?;
    let mut subagent = bot_entry(&deleted);
    subagent.status = "cancelled";
    // The supervisor forgets the bot: a repeated delete or collect
    // answers from this tombstone, like a deleted local child.
    let deleted = super::DeletedChild {
        rlm_child_id: subagent.rlm_child_id.clone(),
        active_session_id: subagent.rlm_child_id.clone(),
        session_id: subagent.session_id.clone(),
        session_name: subagent.session_name.clone(),
        session_dir: subagent.session_dir.clone(),
        started_at_ms: deleted
            .get("createdAt")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        status: subagent.status,
        factory: false,
        answer_preview: None,
        error: "Deleted by parent orchestrator".to_string(),
    };
    this.deleted_children
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(deleted.rlm_child_id.clone(), deleted);
    Ok(RlmDeleteSubagentResult {
        subagent,
        outcome: Some("deleted"),
    })
}

/// `rlm.pull_bot_files`: the supervisor copies `path` out of the owned bot
/// into `dest`, which resolves against this session's directory and must
/// stay inside it.
async fn pull_bot_files(
    this: &SupervisorChildSessionsInner,
    selector: &str,
    path: &str,
    dest: &str,
) -> Result<Vec<String>> {
    let identity = this.identity.lock().expect("identity lock").clone();
    let Some(bot) = owned_bot(this, selector).await? else {
        bail!("No bot matches \"{selector}\" in the current parent session");
    };
    let cwd = identity
        .cwd
        .as_deref()
        .context("rlm.pull_bot_files needs a session directory")?;
    let dest = pull_destination(Path::new(cwd), dest)?;
    let reply = this
        .link
        .request_success(
            json!({
                "type": "pull_bot_files",
                "botId": bot_str(&bot, "botId"),
                "ownerSessionId": identity.session_id.unwrap_or_default(),
                "path": path,
                "dest": dest.to_string_lossy(),
            }),
            BOT_COMMAND_TIMEOUT,
        )
        .await?;
    Ok(reply["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect())
}

/// `dest` against `cwd`, with `.` and `..` folded; refused outside `cwd`,
/// also through a symlink in an existing part of it.
fn pull_destination(cwd: &Path, dest: &str) -> Result<std::path::PathBuf> {
    let mut resolved = std::path::PathBuf::new();
    for component in cwd.join(dest).components() {
        match component {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    let existing = resolved
        .ancestors()
        .find(|path| path.exists())
        .unwrap_or(cwd);
    let inside =
        resolved.starts_with(cwd) && existing.canonicalize()?.starts_with(cwd.canonicalize()?);
    if !inside {
        bail!(
            "the pull destination {dest} is outside the session directory {}",
            cwd.display()
        );
    }
    Ok(resolved)
}

fn bot_str(bot: &Value, field: &str) -> String {
    bot.get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A bot's roster row. A paused or stopped bot has no turn running.
fn bot_entry(bot: &Value) -> RlmSubagentEntry {
    let bot_id = bot_str(bot, "botId");
    RlmSubagentEntry {
        rlm_child_id: bot_id.clone(),
        active_session_id: Some(bot_id.clone()),
        session_id: Some(bot_id.clone()),
        session_name: bot_str(bot, "name"),
        session_dir: bot_session_dir(&bot_id),
        status: match bot.get("status").and_then(Value::as_str) {
            Some("creating" | "running") => "running",
            Some("paused") => "paused",
            Some("error") => "error",
            // Like a deleted local child's tombstone.
            Some("deleted") => "cancelled",
            _ => "completed",
        },
        activity: None,
        tool_use_count: None,
        duration_ms: None,
        answer_preview: None,
        replied_since_task: None,
        progress_note: None,
        label: bot.get("model").and_then(Value::as_str).map(str::to_string),
        last_activity_at: bot.get("lastTurnAt").and_then(Value::as_u64),
        activity_stale_ms: None,
    }
}

/// A bot's `rlm.collect` snapshot. Its answers arrive as agent messages.
fn bot_result(bot: &Value) -> RlmChildResult {
    let entry = bot_entry(bot);
    let (status, settled) = match entry.status {
        "running" => ("running", false),
        "error" => ("error", true),
        "cancelled" => ("cancelled", true),
        _ => ("done", true),
    };
    RlmChildResult {
        rlm_child_id: entry.rlm_child_id,
        session_name: Some(entry.session_name),
        session_dir: Some(entry.session_dir),
        status,
        settled,
        factory_task_busy: None,
        answer_preview: None,
        answer_text: None,
        error: None,
        duration_ms: None,
        tool_uses: None,
        replied_since_task: None,
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        board_posts: None,
    }
}

#[cfg(test)]
mod tests {
    use super::create_session_launch_env;
    use std::collections::BTreeMap;

    #[test]
    fn create_session_carries_the_parents_telemetry_opt_out() {
        let expected = BTreeMap::from([
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("DO_NOT_TRACK".to_string(), "1".to_string()),
            ("PI_OFFLINE".to_string(), "1".to_string()),
            ("PRIME_AGENT_TELEMETRY".to_string(), "0".to_string()),
        ]);
        let mut parent = expected.clone();
        parent.insert("UNRELATED".to_string(), "not forwarded".to_string());
        assert_eq!(
            create_session_launch_env("custom/custom", |key| parent.get(key).cloned()),
            expected
        );
    }

    /// A pull destination through a symlink in the existing part of the
    /// path is refused: the confinement check canonicalizes the deepest
    /// existing ancestor, so `cwd/link/x` with `link` pointing outside
    /// the session directory never resolves.
    #[cfg(unix)]
    #[test]
    fn a_pull_destination_through_a_symlink_is_refused() {
        use super::*;
        let cwd = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), cwd.path().join("link")).unwrap();
        let error = pull_destination(cwd.path(), "link/x.txt").unwrap_err();
        assert!(
            error.to_string().contains("outside the session directory"),
            "{error:#}"
        );
        assert!(!outside.path().join("x.txt").exists());

        // A destination without a symlink still resolves inside `cwd`.
        let plain = pull_destination(cwd.path(), "out/x.txt").unwrap();
        assert_eq!(plain, cwd.path().join("out/x.txt"));
        let nested = pull_destination(cwd.path(), "./out/../out/x.txt").unwrap();
        assert_eq!(nested, cwd.path().join("out/x.txt"));
    }
}
