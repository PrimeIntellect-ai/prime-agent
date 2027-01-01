use super::Value;

macro_rules! prompt {
    () => {
        fn on_turn_start(&self) {
            if let Some(children) = &self.children {
                children.notify_turn_started();
            }
        }

        /// The worker's turn completed: release child prompt tasks waiting on the boundary.
        fn on_turn_done(&self) {
            *self
                .prompt_context_boundary
                .lock()
                .expect("prompt context boundary lock") = None;
            if let Some(children) = &self.children {
                children.notify_turn_done();
            }
        }

        fn run_side_question(
            &self,
            request: SideQuestionRequest,
            signal: &pa_agent::abort::AbortSignal,
            sink: &pa_core::session_engine::side_question::SideQuestionSink,
        ) -> SideQuestionOutcome {
            let model = match self.session_model() {
                Ok(model) => model,
                Err(error) => {
                    return SideQuestionOutcome::Failed {
                        answer: String::new(),
                        error: error.to_string(),
                    }
                }
            };
            let agent = match self.session_agent(&model) {
                Ok(agent) => agent,
                Err(error) => {
                    return SideQuestionOutcome::Failed {
                        answer: String::new(),
                        error: error.to_string(),
                    }
                }
            };
            let question = request.question.clone();
            let previous_turns = request.previous_turns;
            let retry_policy =
                pa_core::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY;
            // TS `unwrapSemanticEdgeStreamFn`: the side call runs on the
            // session's pre-semantic stream fn, so it carries no request id
            // and the ledger records nothing. The engine build always wires
            // it; no fallback to the agent's own fn, which would leak the
            // id-carrying wrapper into the side call.
            // The run bills the engine it started on: a replace during the run must
            // not move the bill to the replacement.
            let built = self.session.blocking_lock().clone();
            let side_stream_fn = built
                .as_deref()
                .and_then(|engine| engine.session.side_question_stream_fn());
            let (Some(built), Some(side_stream_fn)) = (built, side_stream_fn) else {
                return SideQuestionOutcome::Failed {
                    answer: String::new(),
                    error: "Select a model before asking a side question".to_string(),
                };
            };
            let result =
                self.runtime
                    .block_on(pa_core::session_engine::side_question::run_side_question(
                        &agent,
                        side_stream_fn,
                        &question,
                        &previous_turns,
                        &retry_policy,
                        signal,
                        sink,
                    ));
            // The answer never enters the history, but the run's model calls bill the session.
            self.runtime
                .block_on(built.session.record_model_usage(result.usage.clone()));
            match result.status {
                pa_core::session_engine::side_question::SideQuestionStatus::Complete => {
                    SideQuestionOutcome::Complete {
                        answer: result.answer,
                    }
                }
                pa_core::session_engine::side_question::SideQuestionStatus::Cancelled => {
                    SideQuestionOutcome::Aborted {
                        answer: result.answer,
                    }
                }
                pa_core::session_engine::side_question::SideQuestionStatus::Error => {
                    SideQuestionOutcome::Failed {
                        answer: result.answer,
                        error: result
                            .error_message
                            .unwrap_or_else(|| "Side question failed".to_string()),
                    }
                }
            }
        }

        fn run_prompt(
            &self,
            _prompt_index: usize,
            mut request: PromptRequest,
            aborted: &dyn Fn() -> bool,
            emit: &mut dyn FnMut(EngineEvent) -> bool,
        ) {
            let mut emit = self.goal_tracking_emit(emit);
            // The admitted user row carries the skill-expanded text (the
            // transcript renders the skill card).
            if request.message.starts_with("/skill:") {
                request.message = self.expand_skill_submission(&request.message);
            }
            // The batched rows expand in place before admission: the core's
            // batch admission re-expands each row itself, so the raw command must
            // never reach it.
            for row in &mut request.batch {
                if row.text.starts_with("/skill:") {
                    row.text = self.expand_skill_submission(&row.text);
                }
            }
            // Session commands never admit a model turn or record a user row
            // (the durable echo row replaces it). Execute before admission so
            // the idle-wait loop stays reachable only for real turns.
            if let Some(command) =
                crate::session_commands::parse_prompt_session_command(&request.message)
            {
                let Some(execution) = crate::session_commands::run_session_command(
                    self,
                    &command,
                    &request.images,
                    &mut emit,
                ) else {
                    return;
                };
                if let Some(error) = &execution.error {
                    emit(EngineEvent::Done(Err(error.clone())));
                    return;
                }
                // A goal start/resume schedules its continuation context as the
                // turn (an injected custom row): the durable pair precedes the
                // turn it drives — one representation (unchanged `/goal` stays
                // silent).
                if let Some(message) = execution.continuation_message {
                    if !emit(EngineEvent::CustomMessage(
                        crate::session_commands::custom_message_value(&message),
                    )) {
                        return;
                    }
                    self.run_turns(TurnPrompt::Injected(message), aborted, &mut emit);
                } else {
                    emit(EngineEvent::Done(Ok(())));
                }
                return;
            }
            // The injected custom row parses to its session shape first: an
            // unparseable row fails the turn, not double-represents it.
            let injected = match &request.custom_message {
                Some(custom) => {
                    // A missing `timestamp` fills from the type's own serde
                    // default at this parse, so the accepted row below can BE
                    // the parsed row: the frames and the model context carry
                    // one normalized representation.
                    match serde_json::from_value::<pa_types::session::AgentMessage>(custom.clone())
                    {
                        Ok(pa_types::session::AgentMessage::Custom(parsed)) => Some(parsed),
                        Ok(_) => {
                            emit(EngineEvent::Done(Err(
                                "injected custom message must carry role \"custom\"".to_string(),
                            )));
                            return;
                        }
                        Err(error) => {
                            // The row failed to parse: log the requesting turn's
                            // identity (source, agent message id, session file)
                            // plus a summary of the row — never the raw payload,
                            // which can carry base64 image blocks and private
                            // prompt text. The row never reached the transcript,
                            // so this line is the only evidence the sender
                            // leaves; the summary identifies it.
                            let session_file = self
                                .session_file
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .as_deref()
                                .map_or_else(
                                    || "unset".to_string(),
                                    |path| path.display().to_string(),
                                );
                            eprintln!(
                                "{}",
                                injected_custom_parse_failed_log_line(
                                    &request.source,
                                    request.agent_message_id.as_deref(),
                                    &session_file,
                                    custom,
                                    &error,
                                )
                            );
                            emit(EngineEvent::Done(Err(format!(
                                "injected custom message parse failed: {error}"
                            ))));
                            return;
                        }
                    }
                }
                None => None,
            };
            // An injected custom row is host-emitted here. User rows come from the
            // core's MessageEnd after admission (`run_turn_once`), so a prompt that
            // fails before admission leaves no row.
            if let Some(parsed) = &injected {
                if !emit(EngineEvent::CustomMessage(
                    crate::session_commands::custom_message_value(parsed),
                )) {
                    return;
                }
            }
            let turn_prompt = match injected {
                Some(custom) => TurnPrompt::Injected(custom),
                None => TurnPrompt::User {
                    text: request.message.clone(),
                    images: request.images.clone(),
                    batch: request.batch,
                },
            };
            // A batch with image blocks routes to `settings.imageModel` when the
            // session model cannot serve them, or the turn fails with the
            // actionable refusal naming the setting.
            let carries_images = match &turn_prompt {
                TurnPrompt::User { images, batch, .. } => {
                    !images.is_empty() || batch.iter().any(|row| !row.images.is_empty())
                }
                TurnPrompt::Injected(message) => Self::custom_message_carries_images(message),
            };
            if let Err(refusal) = self.arm_image_turn_route(carries_images) {
                emit(EngineEvent::Done(Err(refusal)));
                return;
            }
            self.run_turns(turn_prompt, aborted, &mut emit);
            self.clear_image_route();
        }

        fn abort_in_flight_turn(&self) {
            // The active run aborts and the in-flight fetch cancels; none in flight: nothing.
            let agent = self
                .built_handles()
                .map(|handles| Arc::clone(&handles.turn_agent));
            if let Some(agent) = agent {
                agent.abort();
            }
            self.turn_abort_notify.notify_waiters();
            // The session's kernel stops its current user cell too (attached or
            // detached): the run's own signal cannot reach a cell the run left
            // behind (an auto-backgrounded one), so the abort path targets the
            // execution directly. The interrupt is nonblocking; the kernel's
            // watcher owns the grace and any retirement.
            self.abort_kernel_user_execution();
        }

        /// The scoped idle cancel: stop ONLY a detached (backgrounded) kernel
        /// cell. The queues, the running turn, and attached work stay exactly as
        /// they are; a session without a detached cell answers `false` and
        /// changes nothing.
        fn abort_background_cell(&self) -> bool {
            self.kernel_manager()
                .is_some_and(|manager| manager.abort_detached_execution())
        }

        /// `set_steering_mode` / `set_follow_up_mode`: the queue delivery modes
        /// switch live — the slot feeds any later build, and the agent drains
        /// by the new mode from the next boundary.
        fn set_queue_modes(&self, steering: Option<&str>, follow_up: Option<&str>) {
            {
                let mut modes = self.queue_modes.lock().expect("queue modes");
                if let Some(mode) = steering {
                    modes.0 = Some(mode.to_string());
                }
                if let Some(mode) = follow_up {
                    modes.1 = Some(mode.to_string());
                }
            }
            let agent = self
                .built_handles()
                .map(|handles| Arc::clone(&handles.turn_agent));
            if let Some(agent) = agent {
                if let Some(mode) = steering.and_then(Self::queue_mode) {
                    agent.set_steering_mode(mode);
                }
                if let Some(mode) = follow_up.and_then(Self::queue_mode) {
                    agent.set_follow_up_mode(mode);
                }
            }
        }
    };
}

pub(super) use prompt;

/// The daemon-log line for an injected custom row that failed to parse:
/// the requesting turn's identity (source, agent message id, session file)
/// plus a summary of the row — its `customType`, its top-level keys, and
/// its byte length. Never the raw payload: it can carry base64 image
/// blocks and private prompt text, and the summary is enough to identify
/// the sender. Unit-tested in isolation; the parse site prints it with
/// `eprintln!` (the daemon log captures stderr).
pub(crate) fn injected_custom_parse_failed_log_line(
    source: &str,
    agent_message_id: Option<&str>,
    session_file: &str,
    raw_payload: &Value,
    error: &serde_json::Error,
) -> String {
    let custom_type = raw_payload
        .get("customType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");
    let mut keys: Vec<&str> = Vec::new();
    if let Some(object) = raw_payload.as_object() {
        keys.extend(object.keys().map(String::as_str));
    }
    let bytes = serde_json::to_vec(raw_payload).map_or(0, |payload| payload.len());
    format!(
        "pa-daemon: injected custom message parse failed: {error}; source={source:?} \
         agent_message_id={agent_message_id:?} session_file={session_file:?} \
         customType={custom_type:?} keys={keys:?} bytes={bytes}"
    )
}
