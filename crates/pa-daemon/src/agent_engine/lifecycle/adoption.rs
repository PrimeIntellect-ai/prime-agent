use super::*;

impl AgentSessionEngine {
    /// The async build of the core session, awaited on the caller's
    /// runtime: unbuilt read seams build here.
    pub(crate) async fn ensure_core_session_async(&self, model: &Model) -> anyhow::Result<()> {
        let _build = self.session_build.lock().await;
        {
            let guard = self.session.lock().await;
            if guard.is_some() {
                return Ok(());
            }
        }
        let built = Arc::new(self.build_session(model).await?);
        if let Err(error) = self.adopt_built_session(&built).await {
            self.retire_handles();
            return Err(error);
        }
        self.session.lock().await.replace(built);
        Ok(())
    }

    /// The stale-row guard's deferred durable write: the terminal row
    /// lands AFTER the context adoption, so the active row stops being
    /// rediscovered.
    pub(crate) async fn flush_pending_stale_goal_terminal(&self) {
        let terminal = self
            .stale_goal_terminal_pending
            .lock()
            .expect("stale terminal pending lock")
            .take();
        let Some(terminal) = terminal else {
            return;
        };
        let Some(handles) = self.built_handles() else {
            return;
        };
        let mut session = handles.goal.session.lock().await;
        let normalized = pa_core::goals::normalize_goal_state(terminal);
        match serde_json::to_value(&normalized) {
            Ok(value) => {
                let appended = session
                    .append_custom_entry(pa_core::goals::GOAL_STATE_CUSTOM_TYPE, Some(value))
                    .map(|_| ())
                    .and_then(|()| session.flush_now());
                if let Err(persist_error) = appended {
                    eprintln!("pa-daemon: stale goal terminal persist failed: {persist_error:#}");
                }
            }
            Err(serialize_error) => {
                eprintln!("pa-daemon: stale goal terminal serialize failed: {serialize_error:#}");
            }
        }
    }

    async fn adopt_built_session(&self, built: &Arc<CoreSessionEngine>) -> anyhow::Result<()> {
        self.adopt_handles(Arc::new(
            super::super::core_state::BuiltHandles::of(built).await,
        ));
        if let Some(sink) = self
            .compaction_summary_sink
            .lock()
            .expect("compaction summary sink lock")
            .clone()
        {
            built.session.set_compaction_summary_sink(sink);
        }
        if let Some(sink) = self
            .compaction_summary_reset_sink
            .lock()
            .expect("compaction summary reset sink lock")
            .clone()
        {
            built.session.set_compaction_summary_reset_sink(sink);
        }
        // The in-run autonomous continuation hook (the goal seam keeps its own boundary mint).
        self.install_autonomous_continuation_hook_on(built.session.agent());
        if let Some(children) = &self.children {
            // The per-build semantic-edge handoff: the settle watcher
            // records a returned child's last committed request into this
            // recorder.
            children.set_semantic_edges(built.session.semantic_edges());
        }
        if let Some(handles) = self.built_handles() {
            let mut manager = handles.goal.session.lock().await;
            self.flush_pending_max_depth(&mut manager);
        }
        let pending_branch = self
            .pending_branch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Rehydrate the goal driver from the durable store (a moved
        // branch's latest entry wins), seeding the published baseline so
        // it never announces itself.
        let seed;
        let mut shared_window = None;
        let mut shared_branch = None;
        {
            let path = self
                .session_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(entries) = &pending_branch {
                seed = crate::goal_state_persist::goal_state_in_branch(entries);
            } else {
                let (goal, window, branch) = tokio::task::spawn_blocking(move || {
                    // Window present -> snapshot goal + adopt; the full reader's branch entries
                    // otherwise.
                    let Some(path) = path else {
                        return (None, None, None);
                    };
                    if let Ok(Some(window)) =
                        pa_core::session::window::WindowedSessionStore::open(&path)
                    {
                        let goal = window.goal_state().cloned();
                        (goal, Some(window), None)
                    } else {
                        let store = crate::session_store::SessionFile::open(&path).ok();
                        let goal = store
                            .as_ref()
                            .and_then(crate::goal_state_persist::goal_state_in_session_file);
                        let branch = store.map(|store| store.branch_file_entries());
                        (goal, None, branch)
                    }
                })
                .await?;
                seed = goal;
                shared_window = window;
                shared_branch = branch;
            }
        }
        // Keep the worker's whole durable window, but seed the loop only
        // through the stable pre-admission leaf: rows the worker persisted
        // after sampling it are not this prompt's history.
        let prompt_context_boundary = self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock")
            .clone();
        let entries = pending_branch
            .as_deref()
            .or_else(|| {
                shared_window
                    .as_ref()
                    .map(pa_core::session::window::WindowedSessionStore::entries)
            })
            .or(shared_branch.as_deref());
        if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
            pa_core::session_engine::compaction_trace::trace(
                "daemon.lazy_restore_boundary",
                &serde_json::json!({
                    "kind": match &prompt_context_boundary {
                        Some(PromptContextBoundary::Empty) => "empty",
                        Some(PromptContextBoundary::Leaf(_)) => "leaf",
                        None => "unset",
                    },
                    "retainedUserRows": entries.map_or(0, |entries| entries.iter().filter(|entry|
                        matches!(entry, pa_types::session::FileEntry::Message {
                            message: pa_types::session::AgentMessage::User(_), ..
                        })).count()),
                }),
            );
        }
        let prompt_context = match prompt_context_boundary.as_ref() {
            Some(PromptContextBoundary::Leaf(leaf)) => {
                let entries = entries
                    .filter(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry.id() == Some(leaf.as_str()))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "prompt context boundary {leaf} is absent from the retained transcript"
                        )
                    })?;
                Some(pa_core::session::build_session_context(entries, Some(leaf)).messages)
            }
            Some(PromptContextBoundary::Empty) => Some(Vec::new()),
            None => None,
        };
        if std::env::var_os("PA_COMPACTION_TRACE").is_some() {
            pa_core::session_engine::compaction_trace::trace(
                "daemon.lazy_restore_context",
                &serde_json::json!({
                    "priorUserRows": prompt_context.as_ref().map(|messages| messages.iter().filter(|message|
                        matches!(message, pa_types::session::AgentMessage::User(_))).count()),
                }),
            );
        }
        if let Some(state) = seed {
            // The restore-resurrection guard: an active seed whose
            // trailing turn settled as a terminal provider failure adopts
            // the failure (the active row cannot resurrect the goal).
            let mut stale_error = None;
            if state.status == pa_core::goals::GoalStatus::Active {
                let scan: Option<Vec<pa_types::session::FileEntry>> = pending_branch
                    .clone()
                    .or_else(|| shared_branch.clone())
                    .or_else(|| {
                        shared_window
                            .as_ref()
                            .map(|window| window.entries().to_vec())
                    });
                if let Some(entries) = scan {
                    if let Some(error) = pa_core::goals::stale_active_goal_failure(&entries) {
                        stale_error = Some(error);
                    }
                }
            }
            if let Some(error) = stale_error {
                // The stale-row guard's adoption: the IN-MEMORY driver
                // takes the verdict directly; the DURABLE row is DEFERRED
                // to the post-adoption flush (a write here would be replaced).
                let terminal = pa_core::goals::GoalState {
                    active: false,
                    status: pa_core::goals::GoalStatus::Error,
                    last_reason: Some(error.clone()),
                    last_error: Some(error),
                    ..state.clone()
                };
                if let Some(handles) = self.built_handles() {
                    let mut driver = handles.goal.driver.lock().await;
                    driver.restore_from_persisted(terminal.clone());
                    drop(driver);
                    // The published baseline keeps the RAW row: the first
                    // `goal_update_if_changed` EMITS — the worker's durable
                    // mirror is the ONE path the terminal row reaches the file.
                    *handles.published_goal.lock().expect("published goal lock") = Some(state);
                }
                *self
                    .stale_goal_terminal_pending
                    .lock()
                    .expect("stale terminal pending lock") = Some(terminal);
            } else if let Some(handles) = self.built_handles() {
                let mut driver = handles.goal.driver.lock().await;
                driver.restore_from_persisted(state.clone());
                drop(driver);
                *handles.published_goal.lock().expect("published goal lock") = Some(state);
            }
        }
        if let Some(entries) = pending_branch {
            built.session.rebuild_branch_context(entries).await?;
            if let Some(messages) = prompt_context {
                built
                    .session
                    .agent()
                    .set_messages(messages.iter().filter_map(json_round_trip).collect())
                    .await;
            }
            // A moved branch restores its own park (the early return would leave the previous
            // branch's park armed).
            self.restore_quota_park(built).await;
            self.flush_pending_stale_goal_terminal().await;
            self.finish_prompt_context_adoption(prompt_context_boundary.as_ref());
            return Ok(());
        }
        // Restore the retained context and certified metadata without loading discarded bodies.
        if let Some(window) = shared_window {
            built.session.restore_windowed_context(window).await;
            // This worker holds the runtime lease: exactly one writer per
            // lease certifies the window cache; the release flushes the
            // snapshot.
            built
                .session
                .shared_persistence()
                .lock()
                .await
                .set_append_ownership(pa_core::session::window::AppendOwnership::SessionLeaseHeld);
            self.flush_pending_stale_goal_terminal().await;
        } else if let Some(entries) = shared_branch.take().filter(|entries| !entries.is_empty()) {
            built.session.rebuild_branch_context(entries).await?;
            self.flush_pending_stale_goal_terminal().await;
        }
        if let Some(messages) = prompt_context {
            built
                .session
                .agent()
                .set_messages(messages.iter().filter_map(json_round_trip).collect())
                .await;
        }
        self.restore_quota_park(built).await;
        // The walk allocated transient trees several times the
        // retained size: release the freed heap.
        pa_types::memory_release::trim_freed_heap();
        self.finish_prompt_context_adoption(prompt_context_boundary.as_ref());
        Ok(())
    }

    /// Clear only the boundary this completed adoption observed. A failed
    /// build keeps it for the demand retry, and a newer captured leaf survives.
    fn finish_prompt_context_adoption(&self, adopted: Option<&PromptContextBoundary>) {
        let mut current = self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock");
        if current.as_ref() == adopted {
            *current = None;
        }
    }

    /// Scan the branch entries for the park this branch ended on and re-arm the live park state.
    /// A previous build's park is cleared first, so it never survives onto a
    /// branch that did not park.
    async fn restore_quota_park(&self, built: &CoreSessionEngine) {
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let persistence = built.session.shared_persistence();
        let manager = persistence.lock().await;
        let Some(persisted) = manager.latest_quota_park() else {
            return;
        };
        drop(manager);
        if !self.park_policy().pause_until_reset {
            // Opt-out overrides any persisted park: cancel a still-pending wake
            // (leaving already-fired jobs intact) and only record the clear once
            // no active wake remains.
            let wake_cleared = persisted
                .job_id
                .as_deref()
                .is_none_or(|job_id| self.cancel_quota_resume_job(job_id));
            if wake_cleared {
                self.append_quota_resume_entry_for(Some(persistence), "disabled")
                    .await;
            }
            return;
        }
        let now_ms = crate::util::now_ms();
        if persisted.resume_at_ms <= now_ms {
            // The wake time passed: the durable wake job owns the resume.
            return;
        }
        // A missing wake job is rebuilt and recorded for the next restart;
        // a user-cancelled one is honored by leaving the session unparked.
        let job_id = match &persisted.job_id {
            Some(job_id) => match self.cron_wiring() {
                Some(wiring) => match wiring.store.try_list() {
                    Ok(jobs) => match jobs.iter().find(|job| &job.id == job_id) {
                        Some(job) if job.status == pa_core::cron::JobStatus::Active => {
                            persisted.job_id.clone()
                        }
                        Some(_) => return,
                        None => self.create_quota_resume_job(persisted.resume_at_ms).await,
                    },
                    Err(error) => {
                        eprintln!(
                            "pa-daemon: failed to read cron store during quota park restore; keeping persisted wake job: {error}"
                        );
                        persisted.job_id.clone()
                    }
                },
                None => self.create_quota_resume_job(persisted.resume_at_ms).await,
            },
            None => self.create_quota_resume_job(persisted.resume_at_ms).await,
        };
        if job_id != persisted.job_id {
            // Write through the BUILT session (the installed slot is
            // still empty). A failed write only logs.
            if let Err(write_error) = self
                .append_quota_park_entry(
                    Some(built.session.shared_persistence()),
                    persisted.resume_at_ms,
                    persisted.park_count,
                    job_id.as_deref(),
                    None,
                )
                .await
            {
                eprintln!("pa-daemon: restored quota park entry write failed: {write_error}");
            }
        }
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(QuotaParkState {
            park_count: persisted.park_count,
            resume_at_ms: persisted.resume_at_ms,
            job_id,
            wake_retries: 0,
        });
    }

    /// Retire the live runtime so the next demand seam rebuilds a fresh
    /// session against the moved file. The kernel disposes first — it
    /// must not carry the old session's namespace — and the build gate
    /// is held across the teardown.
    pub(crate) async fn retire_session_runtime(&self) {
        let _build = self.session_build.lock().await;
        let built = self.session.lock().await.take();
        self.retire_handles();
        *self
            .prompt_context_boundary
            .lock()
            .expect("prompt context boundary lock") = None;
        *self
            .quota_park
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The retired session's recorded turn error goes with it: a
        // replacement session's summary must not keep reporting the
        // previous session's `lastError` until its first turn settles.
        *self
            .last_turn_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        // The retired session's inbox goes with it: a replacement's
        // build installs the next session's store, so a retired store
        // can never serve reads or take appends across the swap.
        self.clear_inbox();
        // The retired session's provider target goes with it: a pre-build demand seam resolves the
        // CURRENT model.
        *self.provider_target.write().expect("provider target lock") = None;
        if let Some(engine) = built {
            // The teardown drops the compact-trigger state with a version bump: an in-flight
            // review round never applies its edits.
            engine.session.discard_compact_auto_refine();
            if let Some(telemetry) = &engine.telemetry {
                let _ = telemetry.end().await;
            }
            engine.dispose_kernel().await;
        }
    }

    /// Tear the built session's kernel down. The engine object survives
    /// the call (the worker process outlives its session): the explicit
    /// seam the worker invokes at every session end — the kernel never
    /// outlives the session that owns it.
    pub async fn dispose_kernel(&self) {
        let guard = self.session.lock().await;
        if let Some(engine) = guard.as_deref() {
            engine.dispose_kernel().await;
        }
    }

    /// Build the core session once (same once-only rule as `session_agent`),
    /// through the same guarded funnel.
    pub(crate) fn ensure_core_session(&self, model: &Model) -> anyhow::Result<()> {
        self.runtime
            .block_on(async { self.ensure_core_session_async(model).await })
    }
}
