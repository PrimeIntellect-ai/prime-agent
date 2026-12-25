//! The input handlers behind dispatch: prompt delivery, queue
//! operations, and agent-message delivery.
use super::{
    admit_inbox_notice, enqueue_priority, json, oneshot, parse_custom_message, parse_prompt_images,
    priority_index, response_success, sender_is_child_of, AgentFamilyRelationship,
    AgentMessagePromptPayload, Lane, QueueCheckpoint, QueuePriority, QueuedItem, SessionCore,
    TurnPolicy, TurnWaiter, Worker, AGENT_MESSAGE_SOURCE,
    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION, QUEUED_INPUT_SUSPENDED,
};

use serde_json::Value;

use crate::protocol::{response_failure, DaemonResponse};

impl Worker {
    pub(crate) async fn handle_prompt(&self, payload: &Value, wait: bool) -> DaemonResponse {
        if let Err(response) = self.require_created("prompt") {
            return response;
        }
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // TS has no empty check; this port still rejects a prompt with neither text nor images.
        let images = parse_prompt_images(payload);
        if message.is_empty() && images.is_empty() {
            return response_failure(None, "prompt", "Prompt cannot be empty", None);
        }
        let streaming_behavior = payload.get("streamingBehavior").and_then(Value::as_str);
        let custom_message = match parse_custom_message(payload.get("customMessage")) {
            Ok(custom_message) => custom_message,
            Err(error) => return response_failure(None, "prompt", &error, None),
        };
        // The reserved child-status kinds are daemon provenance: a prompt row
        // claiming one is always a spoof — answered loudly, never parked. The
        // inbox notice kind is the same provenance (the daemon's admission
        // paths own it), so it refuses identically.
        if let Some(row) = custom_message.as_ref() {
            if crate::child_status_notices::is_reserved_child_status_custom_type(row) {
                return response_failure(
                    None,
                    "prompt",
                    &crate::child_status_notices::reserved_intake_error(),
                    None,
                );
            }
            if crate::worker::is_inbox_notice_custom_type(row) {
                return response_failure(
                    None,
                    "prompt",
                    &crate::worker::inbox_notice_intake_error(),
                    None,
                );
            }
        }
        // TS daemon prompts map `resumeIfIdle` to
        // `command.streamingBehavior !== undefined`: while the queued-input
        // suspension is set (post `abort`/manual `compact`), a plain prompt
        // on an idle session is rejected with the TS admission error and a
        // prompt carrying `streamingBehavior` resumes the suspension
        // (TS `_prompt`'s `_resumeSessionInputAdmission()` +
        // `_assertSessionActionAdmissionAvailable()` pair).
        {
            let mut core = self.core.lock().unwrap();
            if core.queued_input_suspended && !core.busy {
                if streaming_behavior.is_none() {
                    drop(core);
                    return response_failure(
                        None,
                        if wait { "prompt_and_wait" } else { "prompt" },
                        QUEUED_INPUT_SUSPENDED,
                        None,
                    );
                }
                core.queued_input_suspended = false;
                core.abort_suspended_queue = false;
                core.abort_requested = false;
            }
        }
        // The prompt-admission bookkeeping (wave b9): a prompt carrying an
        // admission id registers it worker-side; the queued item carries
        // it so the turn runner clears the admission at settle.
        let admission_id = payload
            .get("admissionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        if let Some(admission_id) = &admission_id {
            self.register_prompt_admission(
                admission_id,
                payload.get("clientAdmissionId").and_then(Value::as_str),
            );
        }
        let (done_tx, done_rx) = oneshot::channel();
        let mut started = None;
        let (snapshot, queued_behind_work) = {
            let mut core = self.core.lock().unwrap();
            // TS commits before accepting the prompt into its action queue.
            // Hold the queue lock across this transition and enqueue so a
            // cancellation cannot mistake an accepted prompt for waiting.
            if let Some(id) = &admission_id {
                if !self.prompt_admissions.commit(id) {
                    return response_failure(
                        None,
                        if wait { "prompt_and_wait" } else { "prompt" },
                        "Prompt admission was cancelled.",
                        None,
                    );
                }
            }
            // An idle session runs the prompt immediately: the lane is the
            // work hand-off, not a queue, so the projection did not change
            // (TS prompt admission with queueIfBusy=false never queues).
            let queued_behind_work = core.busy;
            let lane = match streaming_behavior {
                Some("steer") => Lane::Steering,
                // An idle session's prompt IS the next run, so it takes the steering
                // lane — otherwise a steering delivery arriving in the same window would
                // jump the prompt's turn.
                Some(_) | None => {
                    if core.busy {
                        Lane::FollowUp
                    } else {
                        Lane::Steering
                    }
                }
            };
            // This RPC command is human-origin only for a plain user row.
            // Caller-supplied custom rows never gain human priority.
            let priority = if custom_message.is_some() {
                QueuePriority::Background
            } else {
                QueuePriority::Human
            };
            let item = QueuedItem {
                priority,
                preview: None,
                message: message.to_string(),
                custom_message,
                agent_message: None,
                queue_key: None,
                admission_id: admission_id.clone(),
                images: images.clone(),
                // The ack of a prompt the runner takes next waits for its run's
                // `agent_start`: the response's flush gate then delivers that
                // frame first, so a client never holds the ack of a run it
                // cannot see yet. A parked runner answers at once.
                done: if wait {
                    Some(TurnWaiter::Settled(done_tx))
                } else if !queued_behind_work
                    && priority_index(&core.steering, priority) == 0
                    && !core.queued_input_parked(&self.input_pauses)
                {
                    let (started_tx, started_rx) = oneshot::channel();
                    started = Some(started_rx);
                    Some(TurnWaiter::Started(started_tx))
                } else {
                    None
                },
                queue_visible: queued_behind_work,
                policy: if queued_behind_work {
                    TurnPolicy::Queued
                } else {
                    TurnPolicy::Direct
                },
                forced_batch: false,
            };
            match lane {
                Lane::Steering => enqueue_priority(&mut core.steering, item),
                Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
            }
            let snapshot = Self::snapshot_locked(&core);
            (snapshot, queued_behind_work)
        };
        // The admission checkpoint: the admitted prompt is undelivered
        // live work until its turn settles.
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: "prompt_accepted",
        });
        if queued_behind_work {
            let _ = self.emit_action_update(&snapshot);
        }
        self.work_notify.notify_one();
        if !wait {
            // A prompt withdrawn before its run answers on the dropped
            // sender.
            if let Some(started) = started {
                let _ = started.await;
            }
            return response_success(None, "prompt", None);
        }
        match done_rx.await {
            Ok(settle) => match settle.wire_error() {
                None => response_success(None, "prompt_and_wait", None),
                Some(error) => response_failure(None, "prompt_and_wait", &error, None),
            },
            Err(_) => response_failure(None, "prompt_and_wait", "Prompt did not complete", None),
        }
    }

    pub(crate) fn handle_queue(&self, payload: &Value, lane: Lane) -> DaemonResponse {
        if let Err(response) = self.require_created(lane.as_str()) {
            return response;
        }
        // `requireBusy` admits only into a running turn the runner keeps
        // feeding, so it never starts a turn and never resumes a suspension.
        let require_busy = payload.get("requireBusy").and_then(Value::as_bool) == Some(true);
        let command = if lane == Lane::Steering {
            "steer"
        } else {
            "follow_up"
        };
        // These commands are resume sites: an admitted turn with
        // `wake: "immediate"` resumes the suspension.
        if !require_busy {
            self.resume_queued_input();
        }
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let custom_message = match parse_custom_message(payload.get("customMessage")) {
            Ok(custom_message) => custom_message,
            Err(error) => return response_failure(None, lane.as_str(), &error, None),
        };
        // The reserved child-status kinds are daemon provenance: a caller-supplied
        // row claiming one is answered loudly, never parked. The daemon's own
        // notice injection rides this command with the one-shot capability.
        // The inbox notice kind carries the same provenance with NO client
        // route (the daemon's inbox paths admit it), so it refuses outright.
        if let Some(row) = custom_message.as_ref() {
            if crate::child_status_notices::is_reserved_child_status_custom_type(row) {
                let minted = crate::child_status_notices::consume(
                    payload.get("rlmNoticeNonce").and_then(Value::as_str),
                );
                if !minted {
                    return response_failure(
                        None,
                        lane.as_str(),
                        &crate::child_status_notices::reserved_intake_error(),
                        None,
                    );
                }
            }
            if crate::worker::is_inbox_notice_custom_type(row) {
                return response_failure(
                    None,
                    lane.as_str(),
                    &crate::worker::inbox_notice_intake_error(),
                    None,
                );
            }
        }
        // The routed lifecycle class: a minted child-status row lands in
        // the session's durable inbox (class `child-exited`/`child-failed`)
        // and ONE coalesced wake row replaces the loud follow-up turn —
        // the same routing the kernel notices and agent messages take. A
        // disabled inbox, an engine without a store, or a closed session
        // falls back to the direct lane row below.
        if let Some(row) = custom_message.as_ref() {
            if self.route_child_status_notice(row, lane) {
                let command = if lane == Lane::Steering {
                    "steer"
                } else {
                    "follow_up"
                };
                return response_success(None, command, Some(json!({ "queued": true })));
            }
        }
        let mut core = self.core.lock().unwrap();
        if require_busy && (!core.busy || core.queued_input_parked(&self.input_pauses)) {
            return response_success(None, command, Some(json!({ "queued": false })));
        }
        let images = parse_prompt_images(payload);
        let item = QueuedItem {
            priority: if custom_message.is_some() {
                QueuePriority::Background
            } else {
                QueuePriority::Human
            },
            preview: None,
            message: message.to_string(),
            custom_message,
            agent_message: None,
            queue_key: None,
            admission_id: None,
            images,
            done: None,
            queue_visible: true,
            policy: TurnPolicy::Queued,
            forced_batch: false,
        };
        match lane {
            Lane::Steering => enqueue_priority(&mut core.steering, item),
            Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
        }
        let snapshot = Self::snapshot_locked(&core);
        drop(core);
        // The queue-write checkpoint: an undelivered lane is live work. The
        // operation names are TS's journal strings, so the journals stay
        // comparable record-for-record.
        let queued_operation = match lane {
            Lane::Steering => "steer_queued",
            Lane::FollowUp => "follow_up_queued",
        };
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: queued_operation,
        });
        let _ = self.emit_action_update(&snapshot);
        self.work_notify.notify_one();
        response_success(None, command, Some(json!({ "queued": true })))
    }

    /// Route one minted reserved child-status row into the session inbox
    /// (the agent-lifecycle notification class) instead of parking its
    /// full row: the notice becomes one durable inbox entry and one
    /// coalesced wake row carries the arrival. Answers whether the row
    /// routed; a non-reserved row, a disabled inbox, an engine without a
    /// store, or a closed session answers `false` and the caller parks
    /// the direct lane row.
    fn route_child_status_notice(&self, row: &Value, lane: Lane) -> bool {
        if !crate::child_status_notices::is_reserved_child_status_custom_type(row) {
            return false;
        }
        let Some(engine) = self.agent_engine.as_ref() else {
            return false;
        };
        if !crate::agent_inbox::inbox_enabled(&engine.cwd(), &self.config.agent_dir) {
            return false;
        }
        let Some(fields) = pa_core::session_engine::inbox::child_status_notice_fields(row) else {
            return false;
        };
        let Some(inbox) = engine.inbox() else {
            return false;
        };
        let closed_engine = std::sync::Arc::clone(engine);
        let closed = move || closed_engine.session_is_closed();
        match admit_inbox_notice(
            &self.recovery,
            &self.core,
            &self.work_notify,
            &inbox,
            &self.inbox_arrivals,
            fields,
            lane,
            closed,
            Some(engine.as_ref()),
        ) {
            Ok(_queued) => {
                // The routed arrival is a lane change like any other: the
                // refreshed strip must reach the clients (the projection
                // recomputes under the emission lock so a concurrent read
                // hook's newer copy is never overwritten).
                let _ = crate::worker::emit_action_update_fresh(&self.core, &self.events);
                true
            }
            Err(_) => false,
        }
    }

    /// Agent-to-agent delivery: render the `[agent-message from ...]` prompt and queue
    /// it on the requested lane with the `agent_message` custom row (the turn renders
    /// the collapsed card). Answers `queued` when running, else `delivered`.
    pub(crate) fn admit_internal_child_status_notice(
        &self,
        message: pa_types::session::CustomMessage,
        preserve_suspended: bool,
    ) -> bool {
        let content = match &message.content {
            pa_types::ai::UserContent::Text(text) => text.clone(),
            pa_types::ai::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    pa_types::ai::UserContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        if content.is_empty() {
            return false;
        }
        let wire = serde_json::to_value(pa_types::session::AgentMessage::Custom(message))
            .unwrap_or(Value::Null);
        if preserve_suspended {
            let mut core = self.core.lock().unwrap();
            if core.queued_input_suspended {
                core.follow_up.push_back(QueuedItem {
                    priority: QueuePriority::Background,
                    preview: None,
                    message: content,
                    custom_message: Some(wire),
                    agent_message: None,
                    queue_key: None,
                    admission_id: None,
                    images: Vec::new(),
                    done: None,
                    queue_visible: true,
                    policy: TurnPolicy::Injected,
                    forced_batch: false,
                });
                drop(core);
                self.checkpoint_queue(QueueCheckpoint::Admitted {
                    operation: "follow_up",
                });
                let _ = crate::worker::summary::emit_action_update_fresh(&self.core, &self.events);
                return true;
            }
        }
        let nonce = crate::child_status_notices::mint();
        self.handle_queue(
            &json!({
                "message": content,
                "customMessage": wire,
                "rlmNoticeNonce": nonce,
            }),
            Lane::FollowUp,
        )
        .success
    }

    pub(crate) async fn handle_worker_child_terminated(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("worker_child_terminated") {
            return response;
        }
        let child_id = payload
            .get("childId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active_session_id = payload
            .get("activeSessionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let session_name = payload
            .get("sessionName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Child worker exited unexpectedly");
        let notice = if let Some(children) = self
            .agent_engine
            .as_ref()
            .and_then(|engine| engine.children.clone())
        {
            children
                .notify_child_terminated(child_id, active_session_id, session_name, kind, reason)
                .await
        } else {
            None
        };
        let delivered = notice.is_some();
        if let Some(message) = notice {
            self.admit_internal_child_status_notice(message, false);
        }
        response_success(
            None,
            "worker_child_terminated",
            Some(json!({ "delivered": delivered })),
        )
    }

    pub(crate) fn handle_worker_deliver_message(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("worker_deliver_message") {
            return response;
        }
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Err(error) =
            pa_core::session_engine::agent_messaging::normalize_agent_session_message(message)
        {
            return response_failure(None, "worker_deliver_message", &error.to_string(), None);
        }
        // The paused gate (TS `sendAgentSessionMessage` refuses with the
        // same error while `agent_messages_pause` holds the flag).
        if let Err(response) = self.refuse_delivery_if_paused() {
            return response;
        }
        // On a suspended idle session the delivery is rejected with the same
        // admission error as a plain prompt; only the busy carve-out queues it
        // parked.
        {
            let core = self.core.lock().unwrap();
            if core.queued_input_suspended && !core.busy && !core.compacting {
                drop(core);
                return response_failure(
                    None,
                    "worker_deliver_message",
                    QUEUED_INPUT_SUSPENDED,
                    None,
                );
            }
        }
        let sender = payload.get("sender").cloned().unwrap_or(Value::Null);
        // A delivery from one of this session's RLM children counts as the
        // child's reply: the settle watcher withholds the no-reply notice.
        let sender_active_id = sender
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let sender_session_id = sender
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        if sender_active_id.is_some() || sender_session_id.is_some() {
            self.engine
                .mark_child_reply(sender_active_id.unwrap_or_default(), sender_session_id);
        }
        // Sender label precedence (TS `createAgentSessionMessagePrompt`):
        // session name, session id, active session id, client id.
        let sender_name = ["sessionName", "sessionId", "activeSessionId", "clientId"]
            .iter()
            .find_map(|key| sender.get(*key).and_then(Value::as_str))
            .unwrap_or("unknown")
            .to_string();
        // The relationship label derives from the sender's durable parent edge,
        // never the runtime kind alone: a subagent spawned by a DIFFERENT parent
        // is not this session's child.
        let from_relationship = {
            let core = self
                .core
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sender_is_child_of(&sender, &core).then_some(AgentFamilyRelationship::Child)
        };
        let prompt = pa_core::session_engine::agent_messaging::create_agent_session_message_prompt(
            &AgentMessagePromptPayload {
                message: message.to_string(),
                sender_name: sender_name.clone(),
                from_relationship,
            },
        );
        let lane = if payload.get("deliveryMode").and_then(Value::as_str) == Some("follow_up") {
            Lane::FollowUp
        } else {
            Lane::Steering
        };
        // The agent-inbox route (default on): the delivered prompt lands
        // in the session's durable inbox, and ONE short coalesced notice
        // wakes on the delivery's lane instead of steering the full
        // `[agent-message from ...]` row. `agentInbox.enabled: false`
        // restores the direct row below; deliveries past its pending cap
        // still spill into the inbox.
        let inbox_on = self.agent_engine.as_ref().is_some_and(|engine| {
            crate::agent_inbox::inbox_enabled(&engine.cwd(), &self.config.agent_dir)
        });
        let inbox_route = self.agent_engine.as_ref().and_then(|engine| {
            if !inbox_on {
                return None;
            }
            engine
                .inbox()
                .map(|inbox| (std::sync::Arc::clone(engine), inbox))
        });
        // A closing session with the inbox on takes no delivery: no lane
        // row or wake would announce it, so the sender sees the refusal
        // instead of a receipt for a message nothing delivers. The check
        // follows the store lookup: the closing paths mark the session
        // closed before they retire its store, so a store missing because
        // of a close is always seen as closed here (never a raw row on a
        // retiring session).
        if inbox_on
            && self
                .agent_engine
                .as_ref()
                .is_some_and(|engine| engine.session_is_closed())
        {
            return response_failure(
                None,
                "worker_deliver_message",
                "Target session is closed",
                None,
            );
        }
        if let Some((engine, inbox)) = inbox_route {
            return self.deliver_agent_message_via_inbox(
                &engine,
                &inbox,
                InboxAgentDelivery {
                    message,
                    sender_name,
                    sender: &sender,
                    prompt: &prompt,
                    from_relationship,
                    lane,
                },
            );
        }
        let (id, queued, snapshot, target) = {
            let mut core = self.core.lock().unwrap();
            let pending = core.steering.len() + core.follow_up.len();
            if let Err(error) =
                pa_core::session_engine::agent_messaging::assert_agent_message_queue_capacity(
                    pending,
                    DEFAULT_AGENT_MESSAGE_MAX_PENDING_PER_SESSION,
                )
            {
                drop(core);
                // Spill overflow deliveries past the inline pending cap into
                // the session's pull-mode inbox so large fan-in bursts drain
                // through `rlm.inbox.read()` instead of failing at 20 pending.
                if let Some((engine, inbox)) = self.agent_engine.as_ref().and_then(|engine| {
                    engine
                        .inbox()
                        .map(|inbox| (std::sync::Arc::clone(engine), inbox))
                }) {
                    return self.deliver_agent_message_via_inbox(
                        &engine,
                        &inbox,
                        InboxAgentDelivery {
                            message,
                            sender_name,
                            sender: &sender,
                            prompt: &prompt,
                            from_relationship,
                            lane,
                        },
                    );
                }
                return response_failure(None, "worker_deliver_message", &error.to_string(), None);
            }
            let id = pa_core::session_engine::agent_messaging::create_agent_session_message_id();
            let queued = core.busy;
            let target = delivery_target(&core);
            // The queued turn carries the `agent_message` row so the transcript renders
            // the collapsed card, while the row's `content` IS the rendered prompt —
            // the model context stays byte-identical to the plain-prompt delivery.
            let custom_message =
                pa_core::session_engine::agent_messaging::create_agent_session_message_row(
                    &pa_core::session_engine::agent_messaging::AgentSessionMessageRowPayload {
                        id: &id,
                        prompt: &prompt,
                        message,
                        from: &sender,
                        from_relationship,
                        target: Some(&target),
                        timestamp: crate::util::now_ms(),
                    },
                );
            let item = QueuedItem {
                priority: QueuePriority::Background,
                // The labeled queue-strip row: "Agent message
                // received: <details.message>".
                preview: Some(format!(
                    "{}: {message}",
                    pa_core::session_engine::agent_messaging::AGENT_MESSAGE_RECEIVED_PREVIEW_LABEL
                )),
                message: prompt,
                custom_message: Some(custom_message),
                // The agent-message marker: `agent_messages_clear` /
                // `agent_messages_pause` remove exactly these items.
                agent_message: Some(message.to_string()),
                queue_key: None,
                admission_id: None,
                images: Vec::new(),
                done: None,
                queue_visible: true,
                policy: TurnPolicy::Injected,
                forced_batch: false,
            };
            match lane {
                Lane::Steering => enqueue_priority(&mut core.steering, item),
                Lane::FollowUp => enqueue_priority(&mut core.follow_up, item),
            }
            let snapshot = Self::snapshot_locked(&core);
            (id, queued, snapshot, target)
        };
        // The queued agent message is admitted live work — a restart must revive
        // the worker to deliver it (no client reopens the session).
        self.checkpoint_queue(QueueCheckpoint::Admitted {
            operation: match lane {
                Lane::Steering => "steer_queued",
                Lane::FollowUp => "follow_up_queued",
            },
        });
        let _ = self.emit_action_update(&snapshot);
        self.work_notify.notify_one();
        let receipt = agent_message_receipt(&id, &target, message, lane, queued, &sender);
        response_success(None, "worker_deliver_message", Some(receipt))
    }

    pub(crate) fn deliver_agent_message_via_inbox(
        &self,
        engine: &std::sync::Arc<crate::agent_engine::AgentSessionEngine>,
        inbox: &std::sync::Arc<pa_core::session_engine::inbox::SessionInbox>,
        delivery: InboxAgentDelivery<'_>,
    ) -> DaemonResponse {
        let InboxAgentDelivery {
            message,
            sender_name,
            sender,
            prompt,
            from_relationship,
            lane,
        } = delivery;
        let id = pa_core::session_engine::agent_messaging::create_agent_session_message_id();
        let target = delivery_target(&self.core.lock().unwrap());
        // The provenance the targeted reads filter on: the sender
        // name, the message id, and the family relationship.
        let mut meta = serde_json::Map::new();
        meta.insert("id".to_string(), json!(&id));
        meta.insert("from".to_string(), sender.clone());
        if let Some(relationship) = from_relationship {
            meta.insert("relationship".to_string(), json!(relationship.as_str()));
        }
        let notice = pa_core::session_engine::inbox::InboxNotice {
            class: pa_types::inbox_notice::INBOX_CLASS_AGENT_MESSAGE,
            sender: Some(sender_name),
            text: prompt.to_string(),
            meta,
        };
        let closed_engine = std::sync::Arc::clone(engine);
        let queued = match admit_inbox_notice(
            &self.recovery,
            &self.core,
            &self.work_notify,
            inbox,
            &self.inbox_arrivals,
            notice,
            lane,
            move || closed_engine.session_is_closed(),
            Some(engine.as_ref()),
        ) {
            Ok(queued) => queued,
            Err(error) => {
                return response_failure(None, "worker_deliver_message", &error, None);
            }
        };
        let _ = crate::worker::emit_action_update_fresh(&self.core, &self.events);
        let receipt = agent_message_receipt(&id, &target, message, lane, queued, sender);
        response_success(None, "worker_deliver_message", Some(receipt))
    }
}

/// The receiving session's endpoint: the receipt's `target` and the
/// delivered row's `details.target` share the one shape.
fn delivery_target(core: &SessionCore) -> Value {
    let store = core.store.as_ref();
    let mut target = json!({
        "activeSessionId": core.active_session_id,
        "sessionId": store
            .map(crate::session_store::SessionFile::session_id)
            .unwrap_or_default(),
        "runtimeKind": core.runtime_kind,
    });
    if let Some(name) = store
        .and_then(|store| store.session_name())
        .filter(|name| !name.is_empty())
    {
        target["sessionName"] = json!(name);
    }
    target
}

pub(crate) struct InboxAgentDelivery<'a> {
    pub(crate) message: &'a str,
    pub(crate) sender_name: String,
    pub(crate) sender: &'a Value,
    pub(crate) prompt: &'a str,
    pub(crate) from_relationship: Option<AgentFamilyRelationship>,
    pub(crate) lane: Lane,
}

/// The `worker_deliver_message` receipt for one accepted delivery (the
/// direct-row and inbox routes answer the same shape).
fn agent_message_receipt(
    id: &str,
    target: &Value,
    message: &str,
    lane: Lane,
    queued: bool,
    sender: &Value,
) -> Value {
    let timestamp = crate::util::now_iso();
    let mut receipt = json!({
        "id": id,
        "source": AGENT_MESSAGE_SOURCE,
        "target": target,
        "message": message,
        // TS receipts always report `steer`; the follow-up lane is the
        // Rust extension for queue-behind-current-work delivery.
        "deliveryMode": if lane == Lane::FollowUp { "follow_up" } else { "steer" },
    });
    if queued {
        receipt["deliveryStatus"] = json!("queued");
        receipt["queuedAt"] = json!(timestamp);
    } else {
        receipt["deliveryStatus"] = json!("delivered");
        receipt["deliveredAt"] = json!(timestamp);
    }
    if !sender.is_null() {
        receipt["from"] = json!(sender);
    }
    receipt
}
