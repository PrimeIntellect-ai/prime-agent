//! Session creation and reuse on the worker: the create command's
//! construction of the live session.
use super::{
    json, paths, response_failure, response_success, restore_queue_snapshot, session_file_name,
    Arc, EngineModelSelection, Result, RlmSessionIdentity, SessionEngine, SessionFile, VecDeque,
    Worker,
};

use serde::Deserialize as _;
use serde_json::Value;

use crate::agent_engine::CreateSessionResources;
use crate::protocol::DaemonResponse;

impl Worker {
    pub(super) async fn handle_create(&self, payload: &Value) -> DaemonResponse {
        // One create in flight at a time: a concurrent create joins this open and
        // answers with the created summary instead of racing a second init.
        let _create_gate = self.create_gate.lock().await;
        let existing_summary = {
            let (core, inputs) = self.summary_inputs();
            core.created.then(|| self.summary_locked(&core, inputs))
        };
        if let Some(summary) = existing_summary {
            // Idempotent re-create after a supervisor restart or respawn.
            // A respawned worker's re-create re-binds the pane reporter
            // (the session may carry a fresh client env on the payload)
            // and re-reports: a supervisor restart must not leave the
            // pane holding a stale pre-restart state.
            self.rebind_herdr_reporter(payload);
            return response_success(
                None,
                "create",
                Some(serde_json::to_value(&summary).unwrap_or(Value::Null)),
            );
        }
        let session_path = match payload.get("sessionPath").and_then(Value::as_str) {
            Some(path) => match paths::expand_tilde(path) {
                Ok(expanded) => Some(expanded),
                Err(error) => return response_failure(None, "create", &error.to_string(), None),
            },
            None => None,
        };
        let no_session = payload
            .get("noSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_session_id = match payload.get("sessionId").and_then(Value::as_str) {
            Some(id)
                if id.is_empty()
                    || id.contains('/')
                    || id.contains('\\')
                    || id.contains("..")
                    || id.contains('\0') =>
            {
                return response_failure(
                    None,
                    "create",
                    &format!("Invalid sessionId \"{id}\""),
                    None,
                );
            }
            Some(id) => Some(id.to_string()),
            None => None,
        };
        let name = payload.get("name").and_then(Value::as_str);
        let flagged_model = payload.get("model").and_then(Value::as_str).is_some();
        // A revived session restores the model its file pins before the startup
        // chain; an explicit model flag wins. The flags are authoritative for
        // this worker's runtime config and survive every session replacement.
        let requested_thinking = match payload.get("thinking") {
            None => None,
            Some(Value::String(level)) => {
                match pa_ai::models::thinking_level_from_str(level) {
                    Some(level) => Some(level),
                    // The wire contract takes validated levels only: reject
                    // the create loudly instead of silently dropping it.
                    None => {
                        return response_failure(
                            None,
                            "create",
                            &format!(
                                "Invalid thinking level \"{level}\". Valid values: off, minimal, low, medium, high, xhigh, max"
                            ),
                            None,
                        );
                    }
                }
            }
            Some(_) => {
                return response_failure(
                    None,
                    "create",
                    "Invalid thinking level: expected a string",
                    None,
                );
            }
        };
        self.engine.configure_create_model(EngineModelSelection {
            provider: payload
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string),
            model: payload
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            api_key: payload
                .get("apiKey")
                .and_then(Value::as_str)
                .map(str::to_string),
            thinking: requested_thinking,
        });
        // Folded before the background build spawn at the create's tail,
        // so the first build sees them.
        let resources = match CreateSessionResources::deserialize(payload) {
            Ok(resources) => resources,
            Err(error) => {
                return response_failure(
                    None,
                    "create",
                    &format!("Invalid create config: {error}"),
                    None,
                );
            }
        };
        if let Some(agent_engine) = &self.agent_engine {
            if let Some(autonomous) = &resources.autonomous {
                *agent_engine.autonomous.lock().await =
                    pa_core::autonomous::create_autonomous_runtime_state(Some(autonomous), None);
            }
            *agent_engine
                .create_resources
                .write()
                .expect("create resources lock") = resources;
        }
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_string();
        let session_dir = match payload.get("sessionDir").and_then(Value::as_str) {
            Some(dir) => match paths::expand_tilde(dir) {
                Ok(expanded) => expanded,
                Err(error) => return response_failure(None, "create", &error.to_string(), None),
            },
            None => match paths::sessions_dir(&self.config.agent_dir) {
                Ok(dir) => dir,
                Err(error) => return response_failure(None, "create", &error.to_string(), None),
            },
        };
        // RLM recursion identity (children of an RLM parent run at depth+1):
        // the durable create replays these so a respawned child keeps them.
        let (rlm_depth, rlm_max_depth) = match create_payload_rlm_depth(payload) {
            Ok(identity) => identity,
            Err(error) => return response_failure(None, "create", &error, None),
        };
        let parent_session_path = payload
            .get("parentSessionPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        let inherited_board_path = payload
            .get("boardPath")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .map(std::path::PathBuf::from);
        // The subagent runtime identity (TS `runtimeMetadata` on the create
        // command): the child id and the parent's live/persisted ids ride
        // the session summaries so the roster can key children
        // `parentPath#childId` like TS `rosterAgentIdForSummary`. The
        // semantic spawn origin (TS `semanticParentSessionId` +
        // `semanticSpawnedByRequestId`) exists only for this arm: a
        // resumed saved subagent file is a top-level runtime and spawns
        // no edge.
        let (rlm_child_id, parent_active_session_id, parent_session_id, semantic_spawn) =
            match payload.get("runtimeMetadata") {
                // A refine child keeps its subagent identity: the same
                // parent edge routes its proposal reply to the parent.
                Some(metadata)
                    if matches!(
                        metadata.get("kind").and_then(Value::as_str),
                        Some("subagent" | "refine")
                    ) =>
                {
                    let parent_session_id = metadata
                        .get("parentSessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    (
                        metadata
                            .get("rlmChildId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        metadata
                            .get("parentActiveSessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        parent_session_id.clone(),
                        Some(crate::engine::SemanticSpawnOrigin {
                            parent_session_id,
                            spawned_by_request_id: payload
                                .get("spawnedByRequestId")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        }),
                    )
                }
                _ => (None, None, None, None),
            };
        let factory_child = payload
            .get("runtimeMetadata")
            .is_some_and(|metadata| metadata.get("factory").is_some());
        let factory_contract = create_payload_factory_contract(payload);
        let refine_child = payload
            .get("runtimeMetadata")
            .and_then(|metadata| metadata.get("kind"))
            .and_then(Value::as_str)
            == Some("refine");
        let thinking = payload
            .get("thinking")
            .and_then(Value::as_str)
            .map(str::to_string);
        let subagent_effort = match payload.get("subagentEffort") {
            None | Some(Value::Null) => None,
            Some(Value::String(effort)) => match pa_types::ai::subagent_effort_from_str(effort) {
                Some(effort) => Some(effort),
                None => {
                    return response_failure(
                            None,
                            "create",
                            &format!(
                                "Invalid subagent effort \"{effort}\". Valid values: off, low, medium, high"
                            ),
                            None,
                        );
                }
            },
            Some(_) => {
                return response_failure(
                    None,
                    "create",
                    "Invalid subagent effort: expected a string",
                    None,
                );
            }
        };
        // Verification seam (TS children inherit the parent's `sessionConfig`): a
        // scripted parent passes its children's engine file down; product creates carry `None`.
        let child_script = payload
            .get("childScript")
            .and_then(Value::as_str)
            .map(str::to_string);

        // Set by the fresh-path arm when the name landed in its single rewrite:
        // the shared name persist must not append a second `session_info` line.
        let mut name_persisted_by_fresh_arm = false;
        // Set by the continuing arm when it OPENED an existing session file:
        // `is_continuing` reads this arm fact, never an existence check.
        let mut opened_existing_session = false;
        let mut restored_tier: Option<Option<pa_types::ai::ServiceTier>> = None;
        // The fresh arms defer their creation prefix until the create's model
        // selection settles, so the prefix persists the settled startup pick.
        let mut fresh_prefix = FreshPrefixPlan::None;
        let (settings, trace_consent) = pa_core::agent_traces::ContinuousTraceUpload::load_settings(
            std::path::Path::new(&cwd),
            &self.config.agent_dir,
        );
        let traces = |path: &std::path::Path| {
            pa_core::agent_traces::ContinuousTraceUpload::install(
                std::path::Path::new(&cwd),
                &self.config.agent_dir,
                Some(path),
                trace_consent.clone(),
            )
        };
        let mut store = match (&session_path, no_session) {
            (Some(path), false) if path.exists() => {
                let loaded = {
                    let path = path.clone();
                    let agent_dir = self.config.agent_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        let lease = crate::lease::acquire_runtime_session_lease(&path, &agent_dir)?;
                        pa_core::session::manager::repair_jsonl_damage(&path);
                        let mut store = SessionFile::open_windowed(&path)?;
                        store.lease = Some(Arc::new(lease));
                        Ok(store)
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                };
                match loaded {
                    Ok(mut opened) => {
                        opened.trace_upload = traces(&opened.path);
                        opened_existing_session = true;
                        if opened.skipped_lines > 0 {
                            // The rows stay on disk (the append-only
                            // reopen): the skip count is the damage
                            // report the torn-tail repair can act on — a
                            // silent skip is how a torn session degraded
                            // unnoticed (the operator's 2026-10-08
                            // report).
                            eprintln!(
                                "pa-daemon: session {} skipped {} unparsable row(s) on open; they stay on disk",
                                path.display(),
                                opened.skipped_lines
                            );
                        }
                        // The session-model restore records its decision only for a path
                        // this worker opened — a failed open never leaks the binding into a
                        // later create.
                        self.engine.set_session_file(path.clone());
                        // One fold serves all consumers: the model restore takes its saved
                        // context off the store this create just opened.
                        let restored = opened.restored_settings();
                        restored_tier = opened.has_service_tier().then_some(restored.service_tier);
                        let has_thinking_level = opened.has_thinking_level();
                        let saved = crate::agent_engine::saved_session_context_from_parts(
                            &restored,
                            has_thinking_level,
                        );
                        if !flagged_model {
                            self.engine
                                .restore_session_model(path, Some(saved.clone()))
                                .await;
                        }
                        // The saved thinking level restores here when the create carries no
                        // explicit flag; the saved MODEL restores through the engine's
                        // session-model restore.
                        self.engine.configure_model(EngineModelSelection {
                            provider: None,
                            model: None,
                            api_key: None,
                            thinking: requested_thinking.or(saved.thinking),
                        });
                        let append_start = opened.entries.len();
                        append_creation_prefix(
                            &mut opened,
                            self.engine.as_ref(),
                            &self.config.agent_dir,
                            &cwd,
                            false,
                        );
                        let _ = opened.append_session_state("active");
                        // A reopen is APPEND-ONLY (the operator's 2026-10-08
                        // report: a reopened session showed none of the old
                        // messages): the full reader skips malformed rows in
                        // memory, and the legacy full-file rewrite this
                        // arm carried DELETED them from disk — a gap early
                        // in the parent chain took the whole transcript
                        // with it. Only the rows this open appended
                        // persist; the file keeps every original byte for
                        // the torn-tail repair to see.
                        let persisted = opened.persist_appended(append_start);
                        if let Err(error) = persisted {
                            return response_failure(None, "create", &error.to_string(), None);
                        }
                        // Prime the usage fold on the file's final identity,
                        // off the runtime and before the core lock:
                        // summaries under the lock fold only the appended
                        // tail.
                        let primed = path.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::session_store::read_session_info(&primed)
                        })
                        .await;
                        opened
                    }
                    Err(error) => return crate::hold_refusal::create_failure_response(&error),
                }
            }
            (Some(path), false) => {
                let mut created = SessionFile::create(
                    &cwd,
                    parent_session_path.as_deref(),
                    rlm_depth.unwrap_or(0),
                );
                created.set_path(path.clone());
                created.trace_upload = traces(&created.path);
                let acquired = {
                    let path = path.clone();
                    let agent_dir = self.config.agent_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::lease::acquire_runtime_session_lease(&path, &agent_dir)
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|lease| lease)
                };
                match acquired {
                    Ok(lease) => created.lease = Some(Arc::new(lease)),
                    Err(error) => return crate::hold_refusal::create_failure_response(&error),
                }
                if let Err(error) = created.rewrite() {
                    return response_failure(None, "create", &error.to_string(), None);
                }
                fresh_prefix = FreshPrefixPlan::PathBacked { fold_name: false };
                created
            }
            // In-memory session: no file, like the TS `noSession` create.
            (None, true) => {
                let created = match requested_session_id.clone() {
                    Some(id) => SessionFile::create_with_id(
                        &cwd,
                        parent_session_path.as_deref(),
                        rlm_depth.unwrap_or(0),
                        id,
                    ),
                    None => SessionFile::create(
                        &cwd,
                        parent_session_path.as_deref(),
                        rlm_depth.unwrap_or(0),
                    ),
                };
                fresh_prefix = FreshPrefixPlan::InMemory;
                created
            }
            (None, false) => {
                let mut created = match requested_session_id {
                    Some(id) => SessionFile::create_with_id(
                        &cwd,
                        parent_session_path.as_deref(),
                        rlm_depth.unwrap_or(0),
                        id,
                    ),
                    None => SessionFile::create(
                        &cwd,
                        parent_session_path.as_deref(),
                        rlm_depth.unwrap_or(0),
                    ),
                };
                let path = session_dir.join(session_file_name(created.session_id()));
                if path.exists() {
                    return response_failure(
                        None,
                        "create",
                        &format!("Session \"{}\" already exists", created.session_id()),
                        None,
                    );
                }
                created.set_path(path.clone());
                created.trace_upload = traces(&created.path);
                let acquired = {
                    let path = path.clone();
                    let agent_dir = self.config.agent_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::lease::acquire_runtime_session_lease(&path, &agent_dir)
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|lease| lease)
                };
                match acquired {
                    Ok(lease) => created.lease = Some(Arc::new(lease)),
                    Err(error) => return crate::hold_refusal::create_failure_response(&error),
                }
                // One durable write instead of three: the prefix, the `active` state,
                // and the session name land in a single rewrite; the create stays
                // pathless until it succeeds, so no reader reads the file mid-create.
                fresh_prefix = FreshPrefixPlan::PathBacked { fold_name: true };
                created
            }
            (Some(_), true) => {
                return response_failure(
                    None,
                    "create",
                    "Session cannot be both no-session and session-pathed",
                    None,
                );
            }
        };
        // The worker owns the session file; the engine reads it for the
        // system prompt's conversation-log path and the local harness dir.
        if !store.path.as_os_str().is_empty() {
            self.engine.set_session_file(store.path.clone());
        }
        // `--no-session` trees share one ephemeral temp-dir board file across
        // the root and every spawned descendant; an inherited `boardPath` from
        // a `--no-session` parent takes precedence so descendants stay on the
        // same board even if a child itself persists a session file.
        // Only the root that minted the path owns its directory.
        let minted_board_path =
            (inherited_board_path.is_none() && store.path.as_os_str().is_empty()).then(|| {
                pa_core::session_engine::swarm_board::ephemeral_swarm_board_path(store.session_id())
            });
        self.engine
            .set_board_path(inherited_board_path.or_else(|| minted_board_path.clone()));
        self.core.lock().unwrap().minted_board_path = minted_board_path;

        self.engine.configure_startup(opened_existing_session);
        // The fresh arms' deferred creation prefix runs here, once the create's
        // model selection settled; the continuing arm wrote its own prefix above.
        match fresh_prefix {
            FreshPrefixPlan::None => {}
            FreshPrefixPlan::InMemory => {
                append_creation_prefix(
                    &mut store,
                    self.engine.as_ref(),
                    &self.config.agent_dir,
                    &cwd,
                    true,
                );
            }
            FreshPrefixPlan::PathBacked { fold_name } => {
                append_creation_prefix(
                    &mut store,
                    self.engine.as_ref(),
                    &self.config.agent_dir,
                    &cwd,
                    true,
                );
                let _ = store.append_session_state("active");
                if fold_name {
                    if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                        store.append_session_info(name);
                        name_persisted_by_fresh_arm = true;
                    }
                }
                if let Err(error) = store.rewrite() {
                    return response_failure(None, "create", &error.to_string(), None);
                }
            }
        }
        if !name_persisted_by_fresh_arm {
            if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                if let Err(error) =
                    store.persist_entry("session_info", json!({ "name": name.trim() }))
                {
                    return response_failure(None, "create", &error.to_string(), None);
                }
            }
        }
        // Restore the persisted queue snapshot (crash/respawn recovery) from
        // the worker recovery journal.
        let (steering, follow_up, restored_suspended) = {
            let guard = self.recovery.lock().unwrap();
            match guard.as_ref() {
                Some(journal) => restore_queue_snapshot(journal, &self.config.active_session_id),
                None => (VecDeque::new(), VecDeque::new(), false),
            }
        };
        // The session's settings-seeded switches: a restarted session re-seeds
        // its auto-compaction flag from the persisted `compaction.enabled`.
        let (service_tier, steering_mode, follow_up_mode, auto_compaction_enabled) = {
            let queue_mode = |mode: pa_core::settings::QueueModeSetting| -> String {
                match mode {
                    pa_core::settings::QueueModeSetting::All => "all".to_string(),
                    pa_core::settings::QueueModeSetting::OneAtATime => "one-at-a-time".to_string(),
                }
            };
            (
                settings.get_default_service_tier(),
                queue_mode(settings.get_steering_mode()),
                queue_mode(settings.get_follow_up_mode()),
                settings.get_compaction_enabled(),
            )
        };
        // The ACTIVE tier clamps to the model's support; the stored preference
        // keeps the requested tier, so an ineligible model shows the degraded tier.
        let configured_tier = restored_tier.unwrap_or(Some(service_tier));
        let clamped_tier =
            crate::setting_switches::effective_service_tier(configured_tier, self.engine.as_ref());
        self.engine.configure_service_tier(clamped_tier);
        // The abort supervision's terminal record: the rebuilt transcript discloses
        // the abort with the same `compaction_outcome` row the auto-abort arms persist
        // (a manual run persists nothing); the dedup matches the row's fields alone.
        let interrupted_compaction_requested = payload.get("interruptedCompaction").is_some();
        let interrupted_compaction = crate::compaction::interrupted_compaction_disclosure(payload);
        // The disclosure row's landing state: the supervisor consumes the terminal
        // record only once the disclosure is durable (a requested record with no
        // disclosure row is vacuously durable; no requested record adds no key).
        let mut interrupted_compaction_persisted = interrupted_compaction_requested;
        // The core lock stays inside this block: everything after it may await,
        // and a std MutexGuard must never ride an await point.
        let (summary, rlm_depth) = {
            let (mut core, inputs) = self.summary_inputs();
            core.cwd = cwd;
            core.steering = steering;
            core.follow_up = follow_up;
            // The restored lanes carry their suspension: a user-aborted queue
            // revives still parked, never auto-running its prompts.
            core.queued_input_suspended = restored_suspended;
            // A resumed session's tool counter re-seeds from its file: a
            // revived worker keeps the count its roster rows carried.
            core.tool_use_count = store.tool_call_count();
            core.store = Some(store);
            if let Some(disclosure) = &interrupted_compaction {
                if let Some(store) = core.store.as_mut() {
                    let already_disclosed = store.entries().iter().any(|entry| {
                        entry.type_ == "custom_message" && entry.fields == disclosure.row
                    });
                    if !already_disclosed
                        && store
                            .persist_entry_at(
                                "custom_message",
                                disclosure.row.clone(),
                                &disclosure.declared_at,
                            )
                            .is_err()
                    {
                        interrupted_compaction_persisted = false;
                    }
                }
            }
            core.created = true;
            core.abort_requested = false;
            core.abort_suspended_queue = false;
            core.turn_cancelled = false;
            core.turn_completed = false;
            core.last_turn_error = None;
            core.last_user_refine_error = None;
            // A fresh session starts live: the previous close ends with
            // the new session.
            if let Some(agent_engine) = &self.agent_engine {
                agent_engine.clear_session_closed();
            }
            core.auto_compaction_enabled = auto_compaction_enabled;
            core.service_tier = configured_tier;
            core.active_service_tier = clamped_tier;
            core.steering_mode.clone_from(&steering_mode);
            core.follow_up_mode.clone_from(&follow_up_mode);
            // The restored rows carry their forced-batch flag: the batch
            // gate rides the lane, so a restored forced batch keeps its
            // one-turn semantics.
            core.forced_all_steering = core.steering.iter().any(|item| item.forced_batch);
            core.retry_abort_requested = false;
            // The session's depth falls back to the opened file's header: a resumed
            // subagent file carries its persisted depth, so the roster never re-nests
            // it under its original parent.
            let rlm_depth = rlm_depth
                .or_else(|| core.store.as_ref().and_then(SessionFile::rlm_depth))
                .unwrap_or(0);
            core.rlm_depth = rlm_depth;
            core.runtime_kind = if rlm_child_id.is_some() {
                "subagent".to_string()
            } else {
                "top-level".to_string()
            };
            core.rlm_child_id = rlm_child_id;
            // The explicit effort rides the core so the summary keeps it
            // for the saved-session wake (absent stays absent: the wake
            // lets the current settings default resolve).
            core.subagent_effort = subagent_effort;
            core.parent_active_session_id = parent_active_session_id;
            core.parent_session_id = parent_session_id;
            core.child_script.clone_from(&child_script);
            (self.summary_locked(&core, inputs), rlm_depth)
        };
        // The engine's agent-level queues drain per the same modes the
        // worker lane delivers by.
        self.engine
            .set_queue_modes(Some(&steering_mode), Some(&follow_up_mode));
        // Seed the engine's RLM identity: recursion depth and bound, the session's
        // persistence ids, the children's default thinking level.
        if let Err(error) = self.engine.configure_rlm_identity(RlmSessionIdentity {
            rlm_depth,
            rlm_max_depth,
            cwd: Some(summary.cwd.clone()),
            session_id: Some(summary.session_id.clone()),
            session_file: summary.session_file.clone(),
            thinking,
            subagent_effort,
            child_script: child_script.clone(),
            semantic_spawn,
            factory_child,
            factory_contract,
            refine_child,
        }) {
            return response_failure(None, "create", &error.to_string(), None);
        }
        if opened_existing_session {
            self.reseed_rlm_children().await;
        }
        // The built-in Herdr connector binds here, per session: the pane
        // identity comes from the create payload's client env (the client
        // that owns the pane sent it), never from this process's ambient
        // environment — so sessions created in other panes report their
        // own panes regardless of where the supervisor booted (the TS
        // boot-context bug class, not reproduced). A live RLM child never
        // reports: it shares the parent's pane, and a child's turn or quit
        // must not flip or release it. The bind sits PAST the create's
        // last fallible step, so a create that fails never publishes an
        // idle claim for a session the supervisor then tears down (the
        // failed create would otherwise leave the pane ghost-claimed —
        // the force-kill path releases nothing).
        self.rebind_herdr_reporter(payload);
        // The engine renders this summary into the sender identity block
        // of worker-to-worker agent messages.
        if let Ok(summary_value) = serde_json::to_value(&summary) {
            self.engine.set_session_summary(summary_value);
        }
        // Deliberate divergence from TS's eager create build: the response stays
        // model-independent; a build failure surfaces on the first demand seam.
        if let Some(agent_engine) = &self.agent_engine {
            let engine = std::sync::Arc::clone(agent_engine);
            tokio::spawn(async move {
                let Ok(model) = engine.resolve_model() else {
                    return;
                };
                let _ = engine.ensure_core_session_async(&model).await;
            });
        }
        // Bind the schedule catalog onto the session (artifact partition,
        // job rebind, scheduler start) — TS `rebindCronJobsToState`.
        if let Err(error) = self.bind_scheduled_jobs().await {
            return response_failure(None, "create", &error.to_string(), None);
        }
        // Recovery journal writes must not happen while holding the core
        // lock: record_recovery locks the core to read the store.
        let _ = self.record_recovery(true, "create");
        let session_id = summary.session_id.clone();
        if let Some(registration) = &self.registration {
            registration.notify_session_created(session_id);
        }
        // Fire the same background `refreshAvailableModels` as TS session boot: the
        // effect is the on-disk cache file; failures fall back to the cached or
        // bundled catalog without touching the session.
        let agent_dir = self.config.agent_dir.clone();
        tokio::spawn(async move {
            let auth = pa_core::auth::AuthStorage::create(&agent_dir);
            let mut registry =
                pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"));
            let _ = registry.refresh_available_models().await;
        });
        self.work_notify.notify_one();
        // Warm the context-tree cache at session open, so an early `/context`
        // answers from it instead of walking the artifact tree inline.
        self.poke_context_tree_refresh();
        // The delete boundary invalidates the cache's rows for the deleted child
        // immediately (the background refresh would otherwise keep its last row).
        if let Some(agent_engine) = &self.agent_engine {
            if let Some(children) = &agent_engine.children {
                let cache = std::sync::Arc::clone(&self.context_tree);
                children.set_delete_notifier(std::sync::Arc::new(move |child_id| {
                    cache.invalidate_child(child_id);
                }));
                let core = std::sync::Arc::clone(&self.core);
                let events = self.events.clone();
                children.set_child_update_sink(std::sync::Arc::new(move |mut child| {
                    let parent_id = core.lock().unwrap().rlm_child_id.clone();
                    if let Some(parent_id) = parent_id {
                        child["parentId"] = json!(parent_id);
                    }
                    crate::user_bash::emit_session_event_frame(
                        &core,
                        &events,
                        json!({ "type": "rlm_child_update", "child": child }),
                    );
                }));
            }
        }
        let mut data = serde_json::to_value(&summary).unwrap_or(Value::Null);
        if interrupted_compaction_requested {
            data["interruptedCompactionPersisted"] =
                serde_json::json!(interrupted_compaction_persisted);
        }
        // A resumed create just rebuilt the store from the session
        // file: return the load's freed heap to the OS.
        pa_types::memory_release::trim_freed_heap();
        response_success(None, "create", Some(data))
    }

    /// (Re)bind the pane reporter from the create payload (the TS
    /// `session_start` hook): resolve the client env the create carried,
    /// start the reporter for this session's Herdr pane when the session
    /// runs in one, and force-publish the current state with this
    /// session's reference. The previous reporter (a replaced session's,
    /// or a respawn's) is dropped here — its task goes silent without a
    /// release, exactly like the TS replacement arm, so it cannot race
    /// this session's reports on the pane.
    ///
    /// # Panics
    ///
    /// Panics on a poisoned session-core mutex (a holder panicked while
    /// holding it — the worker's standing convention).
    pub(super) fn rebind_herdr_reporter(&self, payload: &Value) {
        let client_env: std::collections::BTreeMap<String, String> = payload
            .get("env")
            .cloned()
            .and_then(|env| serde_json::from_value(env).ok())
            .map(|env| crate::herdr::filter_client_env(&env))
            .unwrap_or_default();
        // TS keys the child skip on the SPAWN OVERRIDE ONLY
        // (`sessionOptionsOverride?.rlmDepth`), never the persisted file
        // depth: a resumed subagent file opened as a top-level session
        // still reports for its own pane (the file's depth serves the
        // roster and usage attribution, not the reporter decision).
        let spawned_as_child = payload
            .get("rlmDepth")
            .and_then(Value::as_u64)
            .is_some_and(|depth| depth > 0);
        let (active, session_ref) = {
            let core = self.core.lock().unwrap();
            (core.busy, Worker::herdr_session_ref(&core))
        };
        let reporter = match crate::herdr::HerdrConfig::from_env(&client_env) {
            Some(config) if !spawned_as_child => {
                // The fresh epoch: bumping the shared counter makes the
                // replaced reporter's task drop its queued boundary
                // events instead of flushing them over this session's
                // pane state.
                let generation = self
                    .herdr_generation
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                crate::herdr::HerdrReporter::start(
                    config,
                    session_ref.clone(),
                    generation,
                    std::sync::Arc::clone(&self.herdr_generation),
                )
            }
            None if !spawned_as_child && self.herdr.lock().unwrap().enabled() => {
                // An idempotent re-create that carries no pane identity
                // (e.g. a replay from a client outside a Herdr pane)
                // must not strip the binding an earlier create or an
                // attach installed — the session keeps reporting for its
                // pane (adopt-if-absent, never rebind to nothing).
                return;
            }
            // Not inside a Herdr pane (the no-op reporter), or a live
            // RLM child: subagents share the parent's pane, so their runs
            // must not flip it and their quits must not release it.
            _ => crate::herdr::HerdrReporter::default(),
        };
        reporter.session_started(active, session_ref);
        *self.herdr.lock().unwrap() = reporter;
    }
}

pub(super) fn active_session_id_of(payload: &[u8]) -> String {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get("activeSessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

pub(super) fn worker_server_capabilities(agent_dir: &std::path::Path) -> Vec<String> {
    // The factory lane advertises only while its opt-in gate reads
    // enabled (`factory.enabled`, default off).
    let mut capabilities = crate::factory_activity::advertised_server_capabilities(agent_dir);
    // The session-plane capability this worker's command set supports:
    // the idle cancel's scoped abort. A client consults the SERVING
    // worker's own advertisement, never the supervisor's — a
    // mixed-version daemon must not route a scoped abort to a worker
    // that would read it as the full abort.
    capabilities.push("background_cell_abort".to_string());
    capabilities
}

/// A factory child's output contract from its create's runtime metadata
/// (`factoryContract`, set by the spawn that carried it). The durable
/// create of a respawned child replays it, so the contract survives a
/// restart.
fn create_payload_factory_contract(payload: &Value) -> Option<Value> {
    payload
        .get("runtimeMetadata")
        .and_then(|metadata| metadata.get("factoryContract"))
        .filter(|contract| contract.is_object())
        .cloned()
}

/// RLM depth fields of a create payload: `(depth, max_depth)`. Values must
/// fit a u32; anything else fails the create instead of silently truncating.
fn create_payload_rlm_depth(payload: &Value) -> Result<(Option<u32>, Option<u32>), String> {
    fn parse(payload: &Value, key: &str) -> Result<Option<u32>, String> {
        match payload.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .map(Some)
                .ok_or_else(|| format!("create {key} must be a non-negative integer")),
        }
    }
    let depth = parse(payload, "rlmDepth")?;
    let max_depth = parse(payload, "rlmMaxDepth")?;
    Ok((depth, max_depth))
}

/// Creation prefix for a daemon-hosted session file: fresh files record all three changes;
/// a reopened session records them only when no earlier entry did. Which fresh create
/// arm still owes its creation prefix (the prefix runs once the model selection settles).
enum FreshPrefixPlan {
    /// Nothing pending: the continuing arm wrote its own prefix.
    None,
    /// The in-memory `noSession` create: the prefix stays in memory, no
    /// rewrite.
    InMemory,
    /// A file-backed fresh session: prefix, `active` state, the optional
    /// single-write name fold, then one rewrite.
    PathBacked { fold_name: bool },
}

fn append_creation_prefix(
    store: &mut SessionFile,
    engine: &dyn SessionEngine,
    agent_dir: &std::path::Path,
    cwd: &str,
    fresh: bool,
) {
    let has_thinking_entry = store.has_thinking_level();
    let has_service_tier_entry = store.has_service_tier();
    let thinking_level = engine
        .effective_thinking_level()
        .unwrap_or_else(|| "off".to_string());
    if fresh {
        if let Some((provider, model_id)) = engine.creation_model() {
            store.append_model_change(&provider, &model_id);
        }
        store.append_thinking_level_change(&thinking_level);
    } else if !has_thinking_entry {
        store.append_thinking_level_change(&thinking_level);
    }
    if fresh || !has_service_tier_entry {
        let settings = pa_core::settings::SettingsManager::create(cwd, agent_dir);
        let service_tier = settings.get_default_service_tier();
        store.append_entry(
            "service_tier_change",
            json!({ "serviceTier": service_tier }),
        );
    }
}

#[cfg(test)]
#[path = "create_collapse_tests.rs"]
mod create_collapse_tests;
