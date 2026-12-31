//! The custom-message & session-command surface: the worker arms for
//! `append_custom_message`, `restore_next_turn`, `restore_actions`, `refine`,
//! and `reload`. Wire contracts are TS-verbatim; the durable rows and
//! broadcasts go through the same paths the turn runner uses.

use serde_json::{json, Value};

use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

/// The session-action recovery snapshot format.
const SESSION_ACTION_RECOVERY_FORMAT_VERSION: u64 = 1;

impl Worker {
    /// `append_custom_message { message }`: append the custom row durably, then
    /// broadcast its `message_start`/`message_end` pair.
    pub(crate) fn handle_append_custom_message(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("append_custom_message") {
            return response;
        }
        let Some(message) = custom_message_value(payload.get("message")) else {
            return response_failure(
                None,
                "append_custom_message",
                "append_custom_message requires a custom message",
                None,
            );
        };
        // The reserved kinds are daemon provenance: a caller-supplied row
        // claiming one is refused loudly, never persisted (the queue-fold
        // anti-spoof rule the prompt, queued-lane, and `restore_actions`
        // intakes already make).
        if let Err(response) = refuse_reserved_custom_row("append_custom_message", &message) {
            return response;
        }
        self.emit_custom_row(&message);
        response_success(None, "append_custom_message", None)
    }

    /// `restore_next_turn { messages }`: park the custom rows; the next delivered
    /// turn replays them as prefix rows, in order, before the accepted prompt.
    pub(crate) fn handle_restore_next_turn(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("restore_next_turn") {
            return response;
        }
        let Some(messages) = payload.get("messages").and_then(Value::as_array) else {
            return response_failure(
                None,
                "restore_next_turn",
                "restore_next_turn requires a messages array",
                None,
            );
        };
        let mut rows = Vec::with_capacity(messages.len());
        for message in messages {
            let Some(row) = custom_message_value(Some(message)) else {
                return response_failure(
                    None,
                    "restore_next_turn",
                    "restore_next_turn requires custom messages",
                    None,
                );
            };
            // The same anti-spoof refusal: a reserved kind refuses the
            // whole array before any row parks.
            if let Err(response) = refuse_reserved_custom_row("restore_next_turn", &row) {
                return response;
            }
            rows.push(row);
        }
        self.core.lock().unwrap().pending_next_turn.extend(rows);
        response_success(None, "restore_next_turn", None)
    }

    /// `restore_actions { snapshot }`: the crash-recovery snapshot of queued session
    /// actions; the TS-verbatim validation errors fail the command.
    pub(crate) fn handle_restore_actions(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("restore_actions") {
            return response;
        }
        let Some(snapshot) = payload.get("snapshot").and_then(Value::as_object) else {
            return response_failure(
                None,
                "restore_actions",
                "restore_actions requires a snapshot",
                None,
            );
        };
        let format_version = snapshot
            .get("formatVersion")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        if format_version != SESSION_ACTION_RECOVERY_FORMAT_VERSION {
            return response_failure(
                None,
                "restore_actions",
                &format!("Unsupported session action recovery format version: {format_version}"),
                None,
            );
        }
        let Some(actions) = snapshot.get("actions").and_then(Value::as_array) else {
            return response_failure(
                None,
                "restore_actions",
                "restore_actions requires a snapshot actions array",
                None,
            );
        };
        // Validation pass first: ids must be unique within the snapshot, and a
        // turn payload's delivery records must correlate to their action.
        let mut seen_ids = std::collections::HashSet::new();
        for action in actions {
            let Some(id) = action.get("id").and_then(Value::as_str) else {
                return response_failure(
                    None,
                    "restore_actions",
                    "restore_actions requires an action id",
                    None,
                );
            };
            if !seen_ids.insert(id.to_string()) {
                return response_failure(
                    None,
                    "restore_actions",
                    &format!("Duplicate session action id: {id}"),
                    None,
                );
            }
            let payload = action.get("payload").unwrap_or(&Value::Null);
            if payload.get("kind").and_then(Value::as_str) == Some("turn") {
                let records = payload
                    .get("records")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let correlated = records
                    .iter()
                    .all(|record| record.get("ownerActionId").and_then(Value::as_str) == Some(id));
                if !correlated {
                    return response_failure(
                        None,
                        "restore_actions",
                        &format!("Session action {id} has invalid delivery correlation"),
                        None,
                    );
                }
            }
            // The reserved child-status kinds are daemon provenance (the queue-fold
            // anti-spoof): a restored row claiming one refuses the whole snapshot
            // before any action admits; only the recovery journal may park one.
            // The inbox notice kind refuses identically (the daemon's inbox
            // paths admit it, never a client-supplied snapshot).
            if let Some(row) = payload.get("customMessage") {
                if crate::child_status_notices::is_reserved_child_status_custom_type(row) {
                    return response_failure(
                        None,
                        "restore_actions",
                        &format!(
                            "{} (action {id})",
                            crate::child_status_notices::reserved_intake_error()
                        ),
                        None,
                    );
                }
                if crate::worker::is_inbox_notice_custom_type(row) {
                    return response_failure(
                        None,
                        "restore_actions",
                        &format!(
                            "{} (action {id})",
                            crate::worker::inbox_notice_intake_error()
                        ),
                        None,
                    );
                }
            }
            // The reserved inbox coalescing keys are daemon provenance
            // too (the anti-spoof rule's key half): a plain-user
            // restore_actions action claiming one parks a row the inbox
            // sweeps would silently delete — the emptied read's key
            // sweep, the next arrival's coalescing replace — so the
            // snapshot refuses before any action admits; only the
            // recovery journal may park one (it replays the daemon's
            // own typed rows).
            if action
                .get("queueKey")
                .and_then(Value::as_str)
                .is_some_and(|key| {
                    matches!(
                        key,
                        crate::worker::INBOX_ARRIVAL_QUEUE_KEY
                            | crate::worker::INBOX_REMINDER_QUEUE_KEY
                    )
                })
            {
                return response_failure(
                    None,
                    "restore_actions",
                    &format!(
                        "Invalid queueKey: the {} and {} queue keys are reserved for \
                         daemon-authored agent-inbox notices (action {id})",
                        crate::worker::INBOX_ARRIVAL_QUEUE_KEY,
                        crate::worker::INBOX_REMINDER_QUEUE_KEY,
                    ),
                    None,
                );
            }
        }
        // Restore pass: each action lands in its delivery lane —
        // `next_turn_boundary` is the steering schedule, `when_run_idle` the follow-up one.
        let restored = {
            let mut core = self.core.lock().unwrap();
            for action in actions {
                let payload = action.get("payload").unwrap_or(&Value::Null);
                let lane_follow_up =
                    action.get("delivery").and_then(Value::as_str) != Some("next_turn_boundary");
                let item = crate::worker::QueuedItem {
                    priority: match action.get("priority").and_then(Value::as_str) {
                        Some("pinned") => crate::worker::QueuePriority::Pinned,
                        Some("user") => crate::worker::QueuePriority::Human,
                        Some(_) => crate::worker::QueuePriority::Background,
                        None if payload
                            .get("customMessage")
                            .is_some_and(|message| !message.is_null())
                            || pa_core::session_engine::agent_messaging::is_agent_session_message_id(
                                action.get("agentMessageId").and_then(Value::as_str),
                            )
                            || !matches!(
                                action.get("source").and_then(Value::as_str),
                                Some("interactive" | "rpc")
                            ) =>
                        {
                            crate::worker::QueuePriority::Background
                        }
                        _ => crate::worker::QueuePriority::Human,
                    },
                    // The labeled `payload.preview` restores, so a heartbeat keeps
                    // its `Heartbeat prompt:` queue row; TS truthiness: an
                    // empty-string preview restores as `None`, falling back to the text.
                    preview: payload
                        .get("preview")
                        .and_then(Value::as_str)
                        .filter(|preview| !preview.is_empty())
                        .map(str::to_string),
                    message: payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    custom_message: payload
                        .get("customMessage")
                        .filter(|message| !message.is_null())
                        .cloned(),
                    agent_message: None,
                    // The action's queue key restores, so a heartbeat keeps its
                    // `heartbeat:<id>` replace-instead-of-stack addressing.
                    queue_key: action
                        .get("queueKey")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    admission_id: None,
                    images: crate::worker::parse_prompt_images(payload),
                    done: None,
                    // TS restores the action's own visibility flag; the stored default is visible.
                    queue_visible: payload
                        .get("queueVisible")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    // `nextTurnContextTiming` "commit" is the client-queued class,
                    // "preparation" the direct hand-off; absent restores as queued.
                    policy: crate::worker::restored_turn_policy(payload),
                    forced_batch: false,
                };
                if lane_follow_up {
                    core.follow_up.push_back(item);
                } else {
                    core.steering.push_back(item);
                }
            }
            actions.len()
        };
        // The recovery state records once per successful restore with busy=true:
        // the lane snapshot rides the same locked read as the verdict, so a revived
        // worker replays them and a concurrent queue clear cannot leave a stale snapshot.
        if restored > 0 {
            self.checkpoint_queue(crate::worker::QueueCheckpoint::Admitted {
                operation: "actions_restored",
            });
            self.work_notify.notify_one();
        }
        response_success(
            None,
            "restore_actions",
            Some(json!({ "restored": restored })),
        )
    }

    /// `refine { instructions?, rollbackId?, global? }` (TS `session.refine`): the
    /// mechanical rollback applies inline (answering its `RefinementResult`); every
    /// planning refinement is the refinement child's — the command spawns it and
    /// returns immediately (fire-and-wake), and the child's proposal applies when
    /// it settles (the apply emits the durable outcome and notice rows and the
    /// `refine_complete` event).
    pub(crate) async fn handle_refine(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("refine") {
            return response;
        }
        let options = pa_core::session_engine::refine::RefineOptions {
            instructions: payload
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::to_string),
            rollback_id: payload
                .get("rollbackId")
                .and_then(Value::as_str)
                .map(str::to_string),
            global: payload
                .get("global")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let origin = {
            let core = self.core.lock().unwrap();
            core.store
                .as_ref()
                .map(|store| (store.session_id().to_string(), core.generation.clone()))
        };
        let engine = std::sync::Arc::clone(&self.engine);
        let is_rollback = options.rollback_id.is_some();
        let result = tokio::task::spawn_blocking(move || {
            if is_rollback {
                engine.run_rollback_refinement(options)
            } else {
                engine
                    .spawn_refinement_child(
                        options,
                        pa_core::session_engine::refine::RefinementSource::User,
                    )
                    .map(|child_id| {
                        serde_json::json!({
                            "refinementChildSpawned": true,
                            "rlmChildId": child_id,
                        })
                    })
            }
        })
        .await
        .unwrap_or_else(|error| Err(anyhow::anyhow!("refinement task failed: {error}")));
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some((session_id, generation)) = &origin {
                    crate::worker::emit_refinement_event_for_generation(
                        &self.core,
                        &self.events,
                        session_id,
                        Some(generation),
                        json!({
                            "type": "refine_failed", "error": format!("{error:#}"),
                        }),
                    );
                }
                return response_failure(None, "refine", &format!("{error:#}"), None);
            }
        };
        // The spawned child answers immediately; its proposal's outcome rows
        // and completion event arrive when it settles.
        if result.get("refinementChildSpawned") == Some(&serde_json::json!(true)) {
            return response_success(None, "refine", Some(result));
        }
        // The rollback's durable rows: the TUI outcome, plus the model-facing
        // notice when edits applied.
        if let (Some((session_id, generation)), Ok(typed)) = (
            &origin,
            serde_json::from_value::<pa_core::refinement::RefinementResult>(result.clone()),
        ) {
            let outcome =
                pa_core::session_engine::refine::create_refinement_outcome_message(&typed);
            if let Ok(value) =
                serde_json::to_value(pa_types::session::AgentMessage::Custom(outcome))
            {
                crate::worker::emit_refinement_row_for_generation(
                    &self.core,
                    &self.events,
                    session_id,
                    Some(generation),
                    &value,
                );
            }
            if typed.applied_edits.iter().any(|edit| edit.applied) {
                let notice = pa_core::session_engine::refine::create_refinement_notice_message(
                    &typed,
                    pa_core::session_engine::refine::RefinementSource::User,
                );
                if let Ok(value) =
                    serde_json::to_value(pa_types::session::AgentMessage::Custom(notice))
                {
                    crate::worker::emit_refinement_row_for_generation(
                        &self.core,
                        &self.events,
                        session_id,
                        Some(generation),
                        &value,
                    );
                }
            }
            crate::worker::emit_refinement_event_for_generation(
                &self.core,
                &self.events,
                session_id,
                Some(generation),
                crate::worker::refine_complete_event(&typed),
            );
        }
        response_success(None, "refine", Some(result))
    }

    /// `reload`: re-read the session's live inputs — the MCP manager
    /// re-reads its settings and auth state, and both model catalog layers
    /// (provider catalog + the account's scoped Prime Inference snapshot,
    /// which carries its authorized private routes) force-refresh bypassing
    /// the 1-hour TTL so `/model` and `rlm.find_models()` immediately see
    /// newly published models. Request auth needs no re-read: the live
    /// session's stream re-resolves it from the credential store on every
    /// provider call, so a `/login` from another process serves the next
    /// request with or without a reload. Offline or failed catalog fetches
    /// preserve the last-good snapshot and return a clean non-fatal
    /// `catalogWarning` note instead of failing the reload. The reload
    /// touches the MCP auth store, whose snapshot takes a blocking lock —
    /// it parks on a blocking thread, the same posture as
    /// `get_mcp_connections`.
    pub(crate) async fn handle_reload(&self) -> DaemonResponse {
        if let Err(response) = self.require_created("reload") {
            return response;
        }
        if let Some(engine) = &self.agent_engine {
            let engine = std::sync::Arc::clone(engine);
            // The blocking thread's reload can fail two ways: the auth
            // store's reload (a malformed document, an unacquirable lock)
            // or the join itself (a panic). Both answer the client's
            // reload with the failure, never a success the session did
            // not apply.
            match tokio::task::spawn_blocking(move || engine.reload_live_inputs()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    return response_failure(
                        None,
                        "reload",
                        &format!("session reload failed: {error}"),
                        None,
                    );
                }
                Err(error) => {
                    return response_failure(
                        None,
                        "reload",
                        &format!("session reload failed: {error}"),
                        None,
                    );
                }
            }
        }
        let agent_dir = self.config.agent_dir.clone();
        let models_json = agent_dir.join("models.json");
        let mut registry = pa_core::models::ModelRegistry::create(
            pa_core::auth::AuthStorage::create(&agent_dir),
            models_json,
        );
        let before_available: Vec<_> = registry.get_available().into_iter().cloned().collect();
        let before_payload = crate::model_catalog::catalog_payload(&registry, &before_available);

        let catalog_report = registry.force_refresh_catalog().await;
        let after_available: Vec<_> = registry.get_available().into_iter().cloned().collect();
        let after_payload = crate::model_catalog::catalog_payload(&registry, &after_available);
        if after_payload != before_payload {
            self.events
                .send(crate::worker::OutboundFrame::model_catalog_changed());
        }
        let data = catalog_report
            .warning_note()
            .map(|warning| json!({ "catalogWarning": warning }));
        response_success(None, "reload", data)
    }
}

/// The reserved custom kinds are daemon provenance (the queue-fold
/// anti-spoof): a caller-supplied row claiming one would spoof the
/// daemon's own notice identity — the reserved RLM child-status kinds and
/// the inbox notice kind — so a client custom-row intake refuses it
/// loudly, never parks it (the same refusal the prompt, queued-lane, and
/// `restore_actions` intakes make).
// DaemonResponse is the wire response struct and is deliberately wide; the
// error channel here carries the whole response, so allow the large-err lint.
#[allow(clippy::result_large_err)]
fn refuse_reserved_custom_row(command: &str, row: &Value) -> Result<(), DaemonResponse> {
    if crate::child_status_notices::is_reserved_child_status_custom_type(row) {
        return Err(response_failure(
            None,
            command,
            &crate::child_status_notices::reserved_intake_error(),
            None,
        ));
    }
    if crate::worker::is_inbox_notice_custom_type(row) {
        return Err(response_failure(
            None,
            command,
            &crate::worker::inbox_notice_intake_error(),
            None,
        ));
    }
    Ok(())
}

/// The wire `CustomMessage` form plus the row's timestamp: the durable row
/// the session appends and broadcasts.
fn custom_message_value(message: Option<&Value>) -> Option<Value> {
    let message = message?.as_object()?;
    let custom_type = message.get("customType")?;
    custom_type.as_str()?;
    let content = message.get("content")?;
    if !matches!(content, Value::String(_) | Value::Array(_)) {
        return None;
    }
    let display = message
        .get("display")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut row = json!({
        "role": "custom",
        "customType": custom_type,
        "content": content,
        "display": display,
        "timestamp": crate::util::now_ms(),
    });
    if let Some(details) = message.get("details").filter(|details| !details.is_null()) {
        row["details"] = details.clone();
    }
    Some(row)
}

#[cfg(test)]
mod tests;
