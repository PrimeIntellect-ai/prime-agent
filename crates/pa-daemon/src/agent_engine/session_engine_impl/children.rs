macro_rules! children {
    () => {
        fn configure_rlm_identity(
            &self,
            identity: crate::engine::RlmSessionIdentity,
        ) -> anyhow::Result<()> {
            // This session's own depth gates the kernel `refine.*` host requests (depth-0 only).
            self.rlm_depth
                .store(identity.rlm_depth, std::sync::atomic::Ordering::Relaxed);
            self.factory_child
                .store(identity.factory_child, std::sync::atomic::Ordering::Relaxed);
            identity
                .factory_contract
                .clone_into(&mut self.factory_contract.lock().expect("factory contract lock"));
            self.refine_child
                .store(identity.refine_child, std::sync::atomic::Ordering::Relaxed);
            if let Some(thinking) = &identity.thinking {
                pa_ai::models::thinking_level_from_str(thinking)
                    .ok_or_else(|| anyhow::anyhow!("unknown thinking level \"{thinking}\""))?;
            }
            // The session's delegation effort: the create flag or a spawn's
            // stepped-down inheritance, else the settings default. Refinement
            // children run a fixed prompt with no delegation machinery, so a
            // configured default must not inject effort instructions there.
            let subagent_effort = resolve_session_subagent_effort(
                identity.subagent_effort,
                identity.refine_child,
                &pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir),
            );
            *self.subagent_effort.write().expect("subagent effort lock") = subagent_effort;
            // The depth bound's precedence: chat override > inherited > global
            // setting > env > default (the shared resolver).
            let (max_depth, source) = pa_core::session_engine::rlm_host::resolve_rlm_max_depth(
                identity.session_file.as_deref(),
                identity.rlm_max_depth,
                &self.cwd(),
                &self.config.agent_dir,
            );
            *self.rlm_max_depth_source.lock().expect("depth source lock") = source;
            // The semantic-edge identity (TS `semanticEdgeLedgerPath` +
            // provenance): a spawned child's ledger lives in its rlm session
            // dir (the session file's parent), a top-level session's in its
            // artifact dir; the durable session id is the ledger identity
            // (the in-memory engine manager's id is per-build). A session
            // without a durable id records nothing.
            let semantic_identity = identity.session_id.clone().map(|session_id| {
                let rlm_session_dir = match &identity.semantic_spawn {
                    Some(_) => identity
                        .session_file
                        .as_deref()
                        .map(std::path::Path::new)
                        .and_then(std::path::Path::parent),
                    None => None,
                };
                let artifact_dir = identity
                    .session_file
                    .as_deref()
                    .map(std::path::Path::new)
                    .and_then(pa_core::session_engine::harness_digest::session_artifact_dir_for_log);
                pa_core::session_engine::semantic_edges::SemanticEdgeIdentity {
                    session_id,
                    ledger_path: pa_core::session_engine::semantic_edges::semantic_edge_ledger_path(
                        rlm_session_dir,
                        artifact_dir.as_deref(),
                    ),
                    parent_session_id: identity
                        .semantic_spawn
                        .as_ref()
                        .and_then(|spawn| spawn.parent_session_id.clone()),
                    spawned_by_request_id: identity
                        .semantic_spawn
                        .as_ref()
                        .and_then(|spawn| spawn.spawned_by_request_id.clone()),
                }
            });
            *self
                .semantic_identity
                .lock()
                .expect("semantic identity lock") = semantic_identity;
            if let Some(children) = &self.children {
                let parent = ParentIdentity {
                    rlm_depth: identity.rlm_depth,
                    rlm_max_depth: max_depth.min(u64::from(u32::MAX)) as u32,
                    model: None,
                    cwd: identity.cwd.clone(),
                    session_id: identity.session_id.clone(),
                    session_file: identity.session_file.clone(),
                    thinking: identity.thinking.clone(),
                    subagent_effort,
                    child_script: identity.child_script,
                    refine_child: identity.refine_child,
                };
                children.set_identity(parent);
            }
            Ok(())
        }

        /// An agent message from one of this session's children arrived: the
        /// registry records it so the child's no-reply notice is withheld.
        fn mark_child_reply(&self, child_active_session_id: &str, child_session_id: Option<&str>) {
            if let Some(children) = &self.children {
                let children = Arc::clone(children);
                let child = child_active_session_id.to_string();
                let durable = child_session_id.map(str::to_string);
                self.runtime.spawn(async move {
                    children
                        .mark_replied_with_session(&child, durable.as_deref())
                        .await;
                });
            }
        }

        fn rlm_child_snapshots(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
            let children = self.children.clone();
            Box::pin(async move {
                let Some(children) = children else {
                    return Vec::new();
                };
                children.child_snapshots().await
            })
        }

        fn semantic_edges_export(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = pa_core::session_engine::semantic_edges::SemanticEdgeSet,
                    > + Send
                    + '_,
            >,
        > {
            let children = self.children.clone();
            let (fallback_session_id, fallback_ledger_path) = {
                let guard = self
                    .semantic_identity
                    .lock()
                    .expect("semantic identity lock");
                (
                    guard.as_ref().map(|identity| identity.session_id.clone()),
                    guard
                        .as_ref()
                        .and_then(|identity| identity.ledger_path.clone()),
                )
            };
            let artifacts_root =
                crate::context_tree_children::session_artifacts_dir(&self.config.agent_dir);
            Box::pin(async move {
                let root_recorder = {
                    let guard = self.session.lock().await;
                    guard
                        .as_deref()
                        .and_then(|engine| engine.session.semantic_edges())
                };
                let root_session_id = root_recorder
                    .as_ref()
                    .map(|recorder| recorder.session_id().to_string())
                    .or(fallback_session_id);
                let root_events = root_recorder.map(|recorder| recorder.events());
                let child_roots = match children {
                    Some(children) => children.semantic_edge_child_roots().await,
                    None => Vec::new(),
                };
                tokio::task::spawn_blocking(move || {
                    collect_and_fold_semantic_edges(
                        root_events,
                        fallback_ledger_path.as_deref(),
                        root_session_id,
                        &artifacts_root,
                        child_roots,
                    )
                })
                .await
                .unwrap_or_default()
            })
        }

        fn rlm_max_depth_status(&self) -> Value {
            let source = *self.rlm_max_depth_source.lock().expect("depth source lock");
            let max_depth = match &self.children {
                Some(children) => children.rlm_max_depth(),
                None => DEFAULT_RLM_MAX_DEPTH,
            };
            json!({ "maxDepth": max_depth, "source": source })
        }

        fn cancel_rlm_child<'a>(
            &'a self,
            child_id: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            Box::pin(async move {
                match &self.children {
                    Some(children) => children.cancel_child_run(child_id).await,
                    None => false,
                }
            })
        }

        fn delete_rlm_subagent<'a>(
            &'a self,
            child_id: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<&'static str>> + Send + 'a>,
        > {
            Box::pin(async move {
                match &self.children {
                    Some(children) => children.delete_inactive_subagent(child_id).await,
                    None => Ok("not_found"),
                }
            })
        }

        fn set_rlm_max_depth(&self, max_depth: u64, global: bool) -> anyhow::Result<Value> {
            if let Some(children) = &self.children {
                children.set_rlm_max_depth(max_depth.min(u64::from(u32::MAX)) as u32);
            }
            *self.rlm_max_depth_source.lock().expect("depth source lock") = "chat";
            // The durable `rlm_max_depth_state` entry: a resumed session
            // re-seeds from it; an unbuilt session parks it (the
            // `pending_branch` pattern).
            self.persist_max_depth_state(max_depth);
            // The global settings write: errors join the `globalError` field,
            // they do not fail the command.
            let mut result = json!({
                "maxDepth": max_depth,
                "source": "chat",
                "globalSaved": false,
            });
            if global {
                if let Some(error) = self.write_global_rlm_max_depth(max_depth) {
                    result["globalError"] = json!(error);
                } else {
                    result["globalSaved"] = json!(true);
                }
            }
            Ok(result)
        }
    };
}

pub(super) use children;

/// Collect the root session's ledger and every descendant child/grandchild
/// ledger (including deleted children and multi-level descendants stored under
/// `session-artifacts/<parent_session_id>/<child_id>`), then fold into a
/// Verifiers [`pa_core::session_engine::semantic_edges::SemanticEdgeSet`].
pub(super) fn collect_and_fold_semantic_edges(
    root_events: Option<Vec<pa_core::session_engine::semantic_edges::SemanticEdgeLedgerEvent>>,
    fallback_ledger_path: Option<&std::path::Path>,
    root_session_id: Option<String>,
    artifacts_root: &std::path::Path,
    child_roots: Vec<(std::path::PathBuf, Option<String>)>,
) -> pa_core::session_engine::semantic_edges::SemanticEdgeSet {
    use std::collections::{HashSet, VecDeque};
    use std::path::{Path, PathBuf};

    use pa_core::session_engine::semantic_edges::{
        fold_semantic_edges, read_ledger_events, semantic_edge_ledger_path, SemanticEdgeLedgerEvent,
    };

    fn canonical_or_raw(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn enqueue_registered_session_ids(
        events: &[SemanticEdgeLedgerEvent],
        pending_session_ids: &mut VecDeque<String>,
    ) {
        for event in events {
            if let SemanticEdgeLedgerEvent::SessionRegistered { session_id, .. } = event {
                pending_session_ids.push_back(session_id.clone());
            }
        }
    }

    let mut ledgers = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut visited_session_ids: HashSet<String> = HashSet::new();
    let mut pending_session_ids: VecDeque<String> = VecDeque::new();
    let mut pending_dirs: VecDeque<PathBuf> = VecDeque::new();

    if let Some(path) = fallback_ledger_path {
        seen_paths.insert(canonical_or_raw(path));
    }
    if let Some(events) = root_events {
        enqueue_registered_session_ids(&events, &mut pending_session_ids);
        if !events.is_empty() {
            ledgers.push(events);
        }
    } else if let Some(path) = fallback_ledger_path {
        let events = read_ledger_events(path);
        enqueue_registered_session_ids(&events, &mut pending_session_ids);
        if !events.is_empty() {
            ledgers.push(events);
        }
    }
    if let Some(session_id) = root_session_id {
        pending_session_ids.push_back(session_id);
    }

    for (dir, session_id) in child_roots {
        pending_dirs.push_back(dir);
        if let Some(session_id) = session_id {
            pending_session_ids.push_back(session_id);
        }
    }

    while !pending_dirs.is_empty() || !pending_session_ids.is_empty() {
        while let Some(dir) = pending_dirs.pop_front() {
            if let Some(ledger_path) = semantic_edge_ledger_path(Some(&dir), None) {
                if seen_paths.insert(canonical_or_raw(&ledger_path)) {
                    let events = read_ledger_events(&ledger_path);
                    if !events.is_empty() {
                        enqueue_registered_session_ids(&events, &mut pending_session_ids);
                        ledgers.push(events);
                    }
                }
            }
        }
        while let Some(session_id) = pending_session_ids.pop_front() {
            if visited_session_ids.insert(session_id.clone()) {
                pending_dirs.extend(crate::context_tree_children::child_session_dirs(
                    &artifacts_root.join(&session_id),
                ));
            }
        }
    }

    fold_semantic_edges(&ledgers)
}

/// The session's delegation effort: the create flag or a spawn's
/// stepped-down inheritance, else the settings default. Refinement
/// children run a fixed prompt with no delegation machinery, so a
/// configured default (`defaultSubagentEffort`) must not inject effort
/// instructions there.
pub(super) fn resolve_session_subagent_effort(
    subagent_effort: Option<pa_types::ai::SubagentEffort>,
    refine_child: bool,
    settings: &pa_core::settings::SettingsManager,
) -> Option<pa_types::ai::SubagentEffort> {
    if refine_child {
        None
    } else {
        subagent_effort.or_else(|| settings.get_default_subagent_effort())
    }
}
