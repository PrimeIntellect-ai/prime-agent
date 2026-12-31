use super::{
    anyhow, json, Arc, DaemonCommand, RosterFamilySeedOwner, Supervisor, Value, WakeRoute,
    ROUTE_TIMEOUT_MS,
};
use anyhow::Context as _;

/// The saved-session wake's create config: the session's durable identity
/// replays — the decision-child flag, the delegation effort the roster row
/// carries (a dropped key would revive the child at the settings default
/// instead of its configured layer), and the parent edge a child's replies
/// route by (children only).
pub(super) fn saved_session_wake_config(
    cwd: &str,
    depth: u64,
    decision_child: bool,
    subagent_effort: Option<pa_types::ai::SubagentEffort>,
    is_child: bool,
    parent_session_path: &str,
) -> Value {
    let mut config = json!({ "cwd": cwd, "rlmDepth": depth });
    if decision_child {
        config["decisionChild"] = json!(true);
    }
    if let Some(effort) = subagent_effort {
        config["subagentEffort"] = json!(effort.wire_name());
    }
    if is_child && !parent_session_path.is_empty() {
        // The spawn's config carries the parent path into the durable
        // create command's rest; the wake keeps that shape so a respawn
        // replays it too.
        config["parentSessionPath"] = json!(parent_session_path);
    }
    config
}

impl Supervisor {
    /// The saved-session wake for a passivated session (TS's tier-2 relaunch); a selector
    /// that resolves to no saved session falls through to the unknown-session error.
    pub(in crate::supervisor) async fn wake_saved_session(
        self: &Arc<Self>,
        selector: &str,
        telemetry_disabled: Option<bool>,
    ) -> WakeRoute {
        let resolve_error = anyhow!("Unknown active session: {selector}");
        match self
            .wake_saved_target(&resolve_error, selector, None, telemetry_disabled)
            .await
        {
            crate::messaging::WakeOutcome::Woken(resident) => WakeRoute::Woken(resident),
            crate::messaging::WakeOutcome::Unknown => {
                // The routing selector is the session's ACTIVE id (the registry key), which
                // the catalog and ledger edges do not carry — the ROSTER row does.
                match self.wake_roster_session(selector, telemetry_disabled).await {
                    Some(crate::messaging::WakeOutcome::Woken(resident)) => {
                        WakeRoute::Woken(resident)
                    }
                    Some(crate::messaging::WakeOutcome::Failed(message)) => {
                        WakeRoute::Fallthrough(message)
                    }
                    Some(crate::messaging::WakeOutcome::Unknown) | None => WakeRoute::Fallthrough(
                        self.restore_failure_for(selector)
                            .unwrap_or_else(|| format!("Unknown active session: {selector}")),
                    ),
                }
            }
            crate::messaging::WakeOutcome::Failed(message) => WakeRoute::Fallthrough(message),
        }
        // The command itself is untouched: the caller rebinds and routes it to the
        // woken resident (the prompt lands as the next turn on the replayed file).
    }

    /// The roster-row wake: a passive (or live-but-unregistered) row carrying
    /// this active session id names the session file to launch a worker over.
    async fn wake_roster_session(
        self: &Arc<Self>,
        selector: &str,
        telemetry_disabled: Option<bool>,
    ) -> Option<crate::messaging::WakeOutcome> {
        let mut files: Vec<String> = {
            let roster = self.roster.lock().unwrap();
            roster
                .by_active_session_id(selector)
                .map(|row| {
                    row.summary
                        .get("sessionFile")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .into_iter()
                .flatten()
                .collect()
        };
        files.sort();
        files.dedup();
        let session_file = files.first()?.clone();
        // The passive row's durable summary carries the child identity: the
        // depth + child id ride the create's rest (without `rest.rlmDepth`
        // the revived child never re-passivates), the runtime kind gates the
        // subagent identity the create arm extracts (a child row must present
        // `kind: "subagent"` or the child id and the parent edge are dropped),
        // the parent path restores the parent edge a revived decision
        // child's replies route by, and the decision flag must replay or the
        // revived decision child boots the agent engine.
        let (
            depth,
            child_id,
            parent_session_id,
            parent_session_path,
            is_child,
            decision_child,
            subagent_effort,
        ) = {
            let roster = self.roster.lock().unwrap();
            roster.by_active_session_id(selector).map_or(
                (
                    0,
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    false,
                    None,
                ),
                |row| {
                    let parent_session_path = row
                        .summary
                        .get("parentSessionPath")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let parent_session_id = std::path::Path::new(&parent_session_path)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    (
                        row.summary
                            .get("rlmDepth")
                            .and_then(Value::as_u64)
                            .unwrap_or_default(),
                        row.summary
                            .get("rlmChildId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        parent_session_id,
                        parent_session_path,
                        row.summary
                            .get("runtimeKind")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind == "subagent"),
                        row.summary.get("decisionChild").and_then(Value::as_bool) == Some(true),
                        row.summary
                            .get("subagentEffort")
                            .and_then(Value::as_str)
                            .and_then(pa_types::ai::subagent_effort_from_str),
                    )
                },
            )
        };
        let cwd = crate::session_store::read_session_info(std::path::Path::new(&session_file))
            .map_or_else(|| "/".to_string(), |info| info.cwd);
        // The identity rides `config.rlmDepth` + `runtime_metadata.rlmChildId` —
        // the keys launch_worker copies into the DURABLE create command's rest.
        let mut config = saved_session_wake_config(
            &cwd,
            depth,
            decision_child,
            subagent_effort,
            is_child,
            &parent_session_path,
        );
        let mut runtime_metadata = json!({ "rlmChildId": child_id });
        if is_child {
            runtime_metadata["kind"] = json!("subagent");
            if !parent_session_id.is_empty() {
                runtime_metadata["parentSessionId"] = json!(parent_session_id);
            }
            if !parent_session_path.is_empty() {
                if let Some(board_path) = self.parent_board_path(&parent_session_path).await {
                    config["boardPath"] = board_path;
                }
            }
        }
        let create = DaemonCommand::Create {
            id: None,
            session_path: Some(session_file.clone()),
            continue_recent: Some(false),
            no_session: None,
            name: None,
            config: Some(config),
            telemetry_disabled,
            runtime_metadata: Some(runtime_metadata),
            lifecycle: None,
            env: None,
            launch_env: None,
            rest: serde_json::Map::default(),
        };
        // Reuse before launching (TS `createOrReuseWorker`): a concurrent revival
        // may already host the file.
        if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
            return Some(crate::messaging::WakeOutcome::Woken(resident));
        }
        // The caller's route budget bounds the WAIT, not the launch: the launch detaches and
        // runs to completion; a timeout tries the join lookup first.
        let launch = tokio::spawn({
            let supervisor = Arc::clone(self);
            let create = create;
            async move {
                supervisor
                    .launch_worker(&create, None, RosterFamilySeedOwner::Registration)
                    .await
            }
        });
        let launched =
            tokio::time::timeout(std::time::Duration::from_millis(ROUTE_TIMEOUT_MS), launch).await;
        match launched {
            Ok(Ok(Ok((resident, _create_summary)))) => {
                self.refresh_roster_entry(&resident).await;
                Some(crate::messaging::WakeOutcome::Woken(resident))
            }
            Ok(Ok(Err(error))) => {
                // The check-and-launch race: the rival wins the session lease while this launch
                // runs, so the loser joins the rival's resident instead of failing its command.
                if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
                    return Some(crate::messaging::WakeOutcome::Woken(resident));
                }
                Some(crate::messaging::WakeOutcome::Failed(format!("{error:#}")))
            }
            Ok(Err(join_error)) => Some(crate::messaging::WakeOutcome::Failed(format!(
                "the revival launch task: {join_error}"
            ))),
            Err(_budget) => {
                if let Some(resident) = self.registry.find_by_session_file(&session_file).await {
                    return Some(crate::messaging::WakeOutcome::Woken(resident));
                }
                Some(crate::messaging::WakeOutcome::Failed(
                    "the revival launch exceeded the route budget; retry the command".to_string(),
                ))
            }
        }
    }

    /// The ledger tombstone for a delete aimed at a STOPPED child: no worker to kill, the
    /// tombstone IS the deletion boundary, persisted before any teardown.
    pub(in crate::supervisor) async fn tombstone_saved_rlm_child(
        self: &Arc<Self>,
        selector: &str,
        child_id: Option<&str>,
        reason: crate::rlm_ledger::RlmLedgerDeleteReason,
    ) -> anyhow::Result<()> {
        let ledger = self
            .rlm_spawn_ledger_for(None)
            .await
            .with_context(|| "resolve the spawn ledger sessions dir".to_string())?;
        // The child's identity: the explicit id the parent's delete carries, else
        // the live ledger edge matching the selector.
        let (session_file, appended) = {
            let ledger = Arc::clone(&ledger);
            let selector = selector.to_string();
            let child_id = child_id.map(str::to_string);
            tokio::task::spawn_blocking(move || -> anyhow::Result<(String, bool)> {
                let edges = ledger
                    .live_edges()
                    .with_context(|| "read the spawn ledger edges".to_string())?;
                if let Some((child_id, session_file)) =
                    resolve_ledger_child(&edges, &selector, child_id.as_deref())
                {
                    ledger
                        .append_delete(&child_id, &session_file, reason)
                        .with_context(|| format!("tombstone RLM subagent {child_id}"))?;
                    return Ok((session_file, true));
                }
                let tombstoned: Vec<_> = ledger
                    .edges(true)
                    .with_context(|| "read the spawn ledger edges".to_string())?
                    .into_iter()
                    .filter(|edge| edge.deleted.is_some())
                    .collect();
                let Some((_, session_file)) =
                    resolve_ledger_child(&tombstoned, &selector, child_id.as_deref())
                else {
                    anyhow::bail!("stopped RLM subagent \"{selector}\" is not in the spawn ledger");
                };
                Ok((session_file, false))
            })
            .await??
        };
        if !appended {
            // A retry after the boundary already stands: an earlier attempt tombstoned the
            // edge and ran its finalize, so only a still-running worker blocks the delete.
            // The first attempt may have stopped after appending its tombstone: the same
            // finalization reruns without writing a second boundary.
            let canonical =
                crate::lease::canonical_session_path(std::path::Path::new(&session_file));
            for (_, descriptor) in
                crate::descriptor::load_descriptors(&self.descriptor_dir, &self.options.socket_path)
            {
                let same_session = descriptor.session_file.as_deref().is_some_and(|file| {
                    crate::lease::canonical_session_path(std::path::Path::new(file)) == canonical
                });
                if same_session
                    && !crate::supervisor::worker_lifecycle::worker_process_gone(
                        descriptor.pid,
                        descriptor.process_start_id.clone(),
                    )
                    .await
                {
                    anyhow::bail!(
                        "deleted RLM subagent \"{selector}\": worker {} (pid {}) is still running; delete refused until it exits",
                        descriptor.worker_id,
                        descriptor.pid
                    );
                }
            }
        }
        // The stopped child's teardown mirrors the resident delete's end state: the archived
        // state and artifact sweep land as a live child's kill leaves them.
        // Live coverage captured AFTER the tombstone append: a wake that registered a resident
        // between the two must be visible here (the archive/sweep skips its tree).
        let live = self.live_session_files().await;
        if self
            .registry
            .find_by_session_file(&session_file)
            .await
            .is_some()
        {
            // A revival raced the delete: the tombstone stands as the durable boundary, but the
            // revived session stays live — no archive, no artifact sweep.
            return Ok(());
        }
        {
            let root = std::path::PathBuf::from(&session_file);
            tokio::task::spawn_blocking(move || {
                crate::stop_cleanup::finalize_archived_stop(&ledger, &root, &live);
            })
            .await?;
        }
        // The sweep unlinks the descendants' transcripts: their spend must be
        // in the usage ledger first.
        let moved = self
            .reconcile_usage(std::path::Path::new(&session_file))
            .await;
        {
            let root = std::path::PathBuf::from(&session_file);
            tokio::task::spawn_blocking(move || {
                crate::saved_session_commands::remove_session_artifacts(&root);
            })
            .await?;
        }
        // The resident delete's end state, continued: no stop ran for this
        // child (its worker was already passivated), so its lingering row goes.
        let canonical = crate::lease::canonical_session_path(std::path::Path::new(&session_file))
            .to_string_lossy()
            .to_string();
        // The rows whose totals the reconcile moved ride the same push.
        let (changed, removed): (Vec<_>, Vec<String>) = {
            let mut roster = self.roster.lock().unwrap();
            let agent_id = roster
                .by_session_file(&canonical)
                .map(|row| row.agent_id.clone());
            if let Some(agent_id) = &agent_id {
                roster.delete(agent_id);
            }
            (roster.restamp_spend(&moved), agent_id.into_iter().collect())
        };
        self.push_roster_update(changed, removed);
        Ok(())
    }
}

/// The ledger edge a delete addresses, as `(child_id, child_file)`. `rlmChildId` is the durable
/// key; the selector is the child's LIVE id, NOT the file stem. Order: (1a) edge matching BOTH
/// the stem and the id; (1b) the LAST edge carrying the id; (2) the stem-matching edge.
fn resolve_ledger_child(
    edges: &[crate::rlm_ledger::RlmLedgerEdge],
    selector: &str,
    child_id: Option<&str>,
) -> Option<(String, String)> {
    let stem_matches = |edge: &crate::rlm_ledger::RlmLedgerEdge| {
        std::path::Path::new(&edge.child)
            .file_stem()
            .is_some_and(|name| name.to_string_lossy() == selector)
    };
    let found = match child_id {
        Some(id) => edges
            .iter()
            .find(|edge| stem_matches(edge) && edge.child_id == id)
            .or_else(|| edges.iter().rev().find(|edge| edge.child_id == id)),
        None => edges.iter().find(|edge| stem_matches(edge)),
    };
    found.map(|edge| (edge.child_id.clone(), edge.child.clone()))
}
