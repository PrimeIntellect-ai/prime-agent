use super::super::{
    create_daemon_replay_info, default_client_capabilities, normalize_client_capabilities,
    response_success, Arc, DaemonResponse, DaemonResumeCursor, Value, Worker,
};
use serde_json::json;

/// The connection-scoped session-attach guard: its Drop releases the
/// registry entry and wakes the runner on every return path; a shared
/// id stays held while another live connection retains it.
pub(super) struct SessionAttachGuard {
    pub(super) worker: Arc<Worker>,
    pub(super) token: String,
}

impl Drop for SessionAttachGuard {
    fn drop(&mut self) {
        self.worker.release_session_attachments(&self.token, true);
    }
}

const ATTACH_TAIL_MESSAGE_BUDGET: usize = 512;

impl Worker {
    pub(crate) fn handle_attach(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("attach") {
            return response;
        }
        // Warm the context-tree cache at every (re)attach: the background walk
        // fills it while the client rebuilds its view.
        self.poke_context_tree_refresh();
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        let capabilities = payload
            .get("capabilities")
            .and_then(Value::as_array)
            .map_or_else(default_client_capabilities, |array| {
                normalize_client_capabilities(
                    &array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                )
            });
        // The routed attach carries the CLIENT's own capability set;
        // a direct-attach client sends none.
        let echoed_client_capabilities = payload
            .get("clientCapabilities")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            });
        let resume_cursor = payload
            .get("resumeCursor")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<DaemonResumeCursor>(value).ok());

        let (mut core, summary_inputs, connection_inputs) = self.attach_inputs();
        // The connection-scoped registry (the fresh bots' release
        // findings): the attach's retention is keyed by the connection
        // token so the release on ANY return path (the guard's Drop)
        // removes exactly what this connection retained — a missing
        // clientId's `anonymous` fallback included. The core lock stays
        // held (the registry's lock nests inside it — the same order
        // the release path uses).
        //
        // The core retain rides the registration's verdict: a token the
        // guard already released (the close beat the detached handler)
        // must not recreate an unowned hold - the registry entry stays
        // empty, so nothing would ever release it and the idle
        // passivation's unattached gate closes forever. A routed attach
        // without a connection token (the supervisor's shape) owns its
        // lifecycle on the routed detach path, so its retain stands.
        let retained = match payload.get("connectionToken").and_then(Value::as_str) {
            Some(token) => self.register_session_attach(token, &client_id),
            None => true,
        };
        if retained && !core.attached_client_ids.iter().any(|id| id == &client_id) {
            core.attached_client_ids.push(client_id.clone());
        }
        let summary = self.summary_locked(&core, summary_inputs);
        let client_capabilities = echoed_client_capabilities
            .clone()
            .unwrap_or_else(|| capabilities.clone());
        let windowed = crate::snapshot_stream::wants_windowed(&client_capabilities);
        let (mut messages, history_before_entry_id, last_user_prompt_ms) = match core.store.as_ref()
        {
            Some(store) if windowed => store
                .transcript_page(&pa_types::daemon::TranscriptPage::End {
                    before: None,
                    limit: ATTACH_TAIL_MESSAGE_BUDGET,
                })
                .map_or((Vec::new(), None, None), |page| {
                    // The resume marker only rides a snapshot with older history.
                    let last_user_prompt_ms =
                        page.more.then(|| store.last_user_prompt_ms()).flatten();
                    (
                        page.messages,
                        page.first_entry_id.filter(|_| page.more),
                        last_user_prompt_ms,
                    )
                }),
            Some(store) => (store.messages(), None, None),
            None => (Vec::new(), None, None),
        };
        // The image-payload elision: `elide_snapshot_images` clients read the
        // transcript without base64 payloads; the client's set is
        // `capabilities` unless the routed attach carried
        // `clientCapabilities`.
        if crate::snapshot_stream::wants_image_elision(&client_capabilities) {
            crate::snapshot_stream::elide_snapshot_image_payloads(&mut messages);
        }
        let state = Self::connection_state_locked(&core, connection_inputs);
        let last_event_sequence = core.last_event_sequence;
        let generation = core.generation.clone();
        let active_session_id = core.active_session_id.clone();
        drop(core);
        let replay =
            create_daemon_replay_info(resume_cursor.as_ref(), last_event_sequence, &generation);
        let cursor = json!({ "generation": generation, "sequence": last_event_sequence });
        let summary_value = serde_json::to_value(&summary).unwrap_or(Value::Null);
        let state_value = serde_json::to_value(&state).unwrap_or(Value::Null);
        // The messages move into the snapshot once (avoiding a second
        // message tree per attach).
        let mut snapshot = json!({
            "activeSessionId": active_session_id,
            "summary": summary_value,
            "state": state_value,
            "messages": Value::Null,
            "lastEventSequence": last_event_sequence,
            "lastEventCursor": cursor,
            // RLM child roster; empty for top-level daemon sessions.
            "children": [],
        });
        snapshot["messages"] = Value::Array(messages);
        if let Some(entry_id) = history_before_entry_id {
            snapshot["historyBeforeEntryId"] = json!(entry_id);
            if let Some(last_user_prompt_ms) = last_user_prompt_ms {
                snapshot["lastUserPromptMs"] = json!(last_user_prompt_ms);
            }
        }
        // Slim clients read summary/messages from the snapshot; duplicating
        // them at the top level would serialize the history twice per attach.
        let slim = capabilities.iter().any(|cap| cap == "slim_attach");
        // TS `createAttachResult` key order: the JSON map preserves insertion
        // order (the wire byte order), so non-slim keys insert at their TS
        // positions, not appended.
        let mut result = json!({
            "protocol": { "name": "prime-agent.daemon", "version": 7 },
            "activeSessionId": active_session_id,
        });
        if !slim {
            result["state"] = summary_value;
            // One message tree lives in the snapshot; the duplicate is
            // cloned out of it.
            result["messages"] = snapshot["messages"].clone();
        }
        result["snapshot"] = snapshot;
        result["replay"] = json!(replay);
        result["lastEventSequence"] = json!(last_event_sequence);
        result["lastEventCursor"] = cursor;
        result["client"] = json!({
            "id": client_id,
            "capabilities": echoed_client_capabilities.unwrap_or(capabilities),
        });
        self.adopt_attach_client_env(payload);

        response_success(None, "attach", Some(result))
    }

    /// Register one connection's retained attach (the per-connection
    /// registry's insert arm; the connection token keys it - a shared
    /// client id across two connections is held by BOTH entries and the
    /// core keeps it until the last one releases). A token the guard
    /// already released is REJECTED (the round-8 bots' finding: the
    /// attach dispatch is detached, so the connection's close can beat
    /// the handler's registration - a late registration would recreate
    /// an unowned attachment that leaks the hold forever). The verdict
    /// rides back to the caller: the attach's CORE retain is taken only
    /// on an accepted registration (the interleave harness's residual
    /// finding - the round-8 belt closed the registry entry, but the
    /// ungated core push still leaked the id in `attached_client_ids`
    /// with no registry entry left to release it).
    pub(crate) fn register_session_attach(&self, token: &str, client_id: &str) -> bool {
        let mut attachments = self.session_attachments.lock().unwrap();
        if self.released_attach_tokens.lock().unwrap().contains(token) {
            return false;
        }
        let ids = attachments.entry(token.to_string()).or_default();
        if !ids.iter().any(|id| id == client_id) {
            ids.push(client_id.to_string());
        }
        true
    }

    /// Release one connection's retained attaches: a shared id leaves the
    /// core only when no other live connection holds it.
    pub(crate) fn release_session_attachments(&self, token: &str, final_release: bool) {
        // `final_release` (the guard's Drop) marks the token dead (the set caps
        // at 8192); the explicit DETACH is NOT final, so a later re-attach
        // re-registers.
        if final_release {
            let mut released = self.released_attach_tokens.lock().unwrap();
            // Clear before the insert: the token released right now is
            // the one most likely to race a late registration, so the
            // overflow must never forget it.
            if released.len() >= 8192 {
                released.clear();
            }
            released.insert(token.to_string());
        }
        let mut core = self.core.lock().unwrap();
        let ids = {
            // The attachments' lock nests INSIDE the core lock (the
            // same order the attach path uses).
            let mut attachments = self.session_attachments.lock().unwrap();
            attachments.remove(token).unwrap_or_default()
        };
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            let held_elsewhere = self
                .session_attachments
                .lock()
                .unwrap()
                .values()
                .any(|other| other.iter().any(|entry| entry == id));
            if !held_elsewhere {
                core.attached_client_ids.retain(|entry| entry != id);
            }
        }
        drop(core);
        // The runner's park re-arms: the released hold opens the idle
        // passivation's unattached gate for a now-detached child.
        self.work_notify.notify_one();
    }

    pub(crate) fn handle_detach(&self, payload: &Value) -> DaemonResponse {
        let client_id = payload
            .get("clientId")
            .and_then(Value::as_str)
            .unwrap_or("anonymous")
            .to_string();
        self.side_questions.abort_for_client(&client_id);
        // The detaching client's input-pause leases go with the detach
        // (TS worker `detach` arm releases the client's pauses).
        self.release_input_pauses_for_detach(&client_id);
        // The connection-scoped release first (the shared-id reconnect keeps
        // its own hold); the direct core retain below stays as the detach's
        // own belt.
        if let Some(token) = payload.get("connectionToken").and_then(Value::as_str) {
            self.release_session_attachments(token, false);
        }
        let mut core = self.core.lock().unwrap();
        // The detach removes the id only when no other live connection
        // still retains it.
        let held_elsewhere = self
            .session_attachments
            .lock()
            .unwrap()
            .values()
            .any(|other| other.iter().any(|entry| entry == &client_id));
        if !held_elsewhere {
            core.attached_client_ids.retain(|id| id != &client_id);
        }
        drop(core);
        // The notify re-arms the runner's idle-passivation window now
        // that the client detached.
        self.work_notify.notify_one();
        response_success(None, "detach", None)
    }

    fn adopt_attach_client_env(&self, payload: &Value) {
        // Client-env adoption (TS `adoptClientEnv`): a pane opening an
        // env-less session (e.g. cron-created) hands its Herdr identity
        // to the reporter — adopt-if-absent, never overwrite: a session
        // that already reports for its creating pane keeps it, so
        // watchers must not send env at all (the client contract) and a
        // second pane cannot steal the identity mid-session.
        {
            let client_env: std::collections::BTreeMap<String, String> = payload
                .get("env")
                .cloned()
                .and_then(|env| serde_json::from_value(env).ok())
                .map(|env| crate::herdr::filter_client_env(&env))
                .unwrap_or_default();
            if let Some(config) = crate::herdr::HerdrConfig::from_env(&client_env) {
                let (active, session_ref, rlm_depth) = {
                    let core = self.core.lock().unwrap();
                    (core.busy, Worker::herdr_session_ref(&core), core.rlm_depth)
                };
                if rlm_depth == 0 {
                    // The adopt is check-and-install under ONE lock
                    // hold (no await inside): two concurrent attaches
                    // cannot both observe the slot disabled and each
                    // install a reporter — the loser would flip the
                    // pane with a stray report. The first attach wins,
                    // the second's is a no-op, and a watcher that sends
                    // no env never reaches here at all.
                    let mut slot = self.herdr.lock().unwrap();
                    if !slot.enabled() {
                        let generation = self
                            .herdr_generation
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        let reporter = crate::herdr::HerdrReporter::start(
                            config,
                            session_ref.clone(),
                            generation,
                            std::sync::Arc::clone(&self.herdr_generation),
                        );
                        reporter.session_started(active, session_ref);
                        *slot = reporter;
                    }
                }
            }
        }
    }
}
