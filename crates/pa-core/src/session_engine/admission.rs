use super::slash_commands::parse_session_command;
use super::{
    session_message_to_loop, user_prompt_message, AgentSession, PromptOptions, PromptOutcome,
    SessionAgentMessage, SessionSlashCommand, StreamingBehavior,
};

/// Whether one admission failure is the busy slot refusal: the agent's run
/// slot was taken between this session's idle sample and its attempt. The
/// agent types every slot-refusal bail as `AgentContinueError::Busy`; a
/// STARTED prompt's own execution or listener failure is never classified
/// here (the original error must surface, and the row must not queue twice).
fn is_busy_slot_refusal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<pa_agent::agent::AgentContinueError>()
        .is_some_and(|error| error.code == pa_agent::agent::AgentContinueErrorCode::Busy)
}

impl AgentSession {
    /// Submit a prompt. Session commands (compact/refine/goal/autonomous)
    /// are recognized before admission and never reach the model.
    ///
    /// # Errors
    ///
    /// The underlying prompt admission error (see [`AgentSession::prompt_with_images`]).
    pub async fn prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        self.prompt_with_images(text, Vec::new(), options).await
    }

    /// Admit an injected custom message as the turn's prompt (TS
    /// `_promptInjectedMessage`): the loop context and transcript hold ONE
    /// representation — the custom row itself — while the provider request
    /// carries its user-role view; never template-expanded or command-parsed.
    ///
    /// # Errors
    ///
    /// Error when the session is busy, the digest capture fails, or the
    /// agent rejects the prompt.
    pub async fn prompt_injected_message(
        &self,
        message: &pa_types::session::CustomMessage,
    ) -> anyhow::Result<PromptOutcome> {
        self.run_injected_message(message, None).await
    }

    async fn run_injected_message(
        &self,
        message: &pa_types::session::CustomMessage,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<PromptOutcome> {
        let state = self.agent.state().await;
        let busy = state.is_streaming;
        if busy {
            return Err(anyhow::Error::new(pa_agent::agent::AgentContinueError::busy(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.",
            )));
        }
        let mut prompt_messages = Vec::new();
        let digest_row = self.pending_digest_prompt_row().await?;
        if let Some(digest_row) = &digest_row {
            prompt_messages.push(digest_row.clone());
        }
        let next_turn_rows = self.take_next_turn_rows_raw();
        prompt_messages.extend(
            next_turn_rows.iter().filter_map(|row| {
                session_message_to_loop(&SessionAgentMessage::Custom(row.clone()))
            }),
        );
        prompt_messages.extend(self.chisle_turn_row().await);
        let custom_row = session_message_to_loop(&SessionAgentMessage::Custom(message.clone()))
            .ok_or_else(|| anyhow::anyhow!("injected custom message conversion failed"))?;
        // The dispatch-time routing fires for every dispatched turn; injected
        // rows do not re-run the route decision (a goal objective start's
        // images ride the row's content and the row runs on the session's
        // model), so a route left by the previous turn clears here.
        self.apply_image_model_routing(&[], &[]).await?;
        prompt_messages.push(custom_row);
        let input = pa_agent::agent::AgentPromptInput::Messages(prompt_messages);
        if let Err(error) = self.agent.prompt_with_start_signal(input, started).await {
            // The rows never reached a run (the slot refusal): put them
            // back — a lost race must not lose the harness digest or the
            // queued restore notices (the queueing fallback then carries
            // them into the next admission).
            if is_busy_slot_refusal(&error) {
                if digest_row.is_some() {
                    self.rearm_digest_pending();
                }
                for row in next_turn_rows {
                    self.queue_next_turn_row(row);
                }
            }
            return Err(error);
        }
        Ok(PromptOutcome::Prompt)
    }

    /// Admit an injected custom message with the delivery's streaming
    /// behavior (the TS `_promptInjectedMessage` contract: queued with
    /// `streamingBehavior` + `queueIfBusy`, never rejected): a BUSY session
    /// queues the row onto the agent's steering or follow-up queue —
    /// [`PromptOutcome::Queued`], the running turn's next boundary or the
    /// next run's poll delivers it — while an idle session admits it as the
    /// turn's prompt exactly like [`AgentSession::prompt_injected_message`].
    ///
    /// # Errors
    ///
    /// Error when the digest capture fails or the agent rejects the prompt;
    /// a busy session never errors here (the behavior queues instead).
    pub async fn prompt_injected_message_with_behavior(
        &self,
        message: &pa_types::session::CustomMessage,
        behavior: StreamingBehavior,
    ) -> anyhow::Result<PromptOutcome> {
        self.prompt_injected_message_with_start_signal(message, behavior, None)
            .await
    }

    /// Deliver as in [`Self::prompt_injected_message_with_behavior`], signaling
    /// registration only for a new run. A queued delivery closes the sender
    /// without firing it. The result includes any failure of the new run.
    ///
    /// # Errors
    ///
    /// Returns a digest, message conversion, admission or run failure.
    pub async fn prompt_injected_message_with_start_signal(
        &self,
        message: &pa_types::session::CustomMessage,
        behavior: StreamingBehavior,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<PromptOutcome> {
        let queue_row = |behavior: StreamingBehavior| -> anyhow::Result<()> {
            let row = session_message_to_loop(&SessionAgentMessage::Custom(message.clone()))
                .ok_or_else(|| anyhow::anyhow!("injected custom message conversion failed"))?;
            match behavior {
                StreamingBehavior::Steer => self.agent.steer(row),
                StreamingBehavior::FollowUp => self.agent.follow_up(row),
            }
            Ok(())
        };
        let state = self.agent.state().await;
        // The busy decision consults the active-run slot beside the stream
        // state: the slot is taken before `is_streaming` flips and released
        // after it clears, so neither window misreads an active run as idle.
        if state.is_streaming || self.agent.has_active_run() {
            queue_row(behavior)?;
            // The parked row is not a finished turn: the caller threads
            // the outcome to its settle (the daemon's delivery seat waits
            // for the running run and drains it).
            return Ok(PromptOutcome::Queued);
        }
        match self.run_injected_message(message, started).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                // The idle admission can still lose the run slot to a
                // starting turn (the idle sample and `Agent::prompt`'s slot
                // check are separate reads): the caller's behavior applies —
                // queue the row on its lane, never reject it. A failure of
                // a prompt that DID start surfaces unchanged.
                if is_busy_slot_refusal(&error) {
                    queue_row(behavior)?;
                    return Ok(PromptOutcome::Queued);
                }
                Err(error)
            }
        }
    }

    /// The batched co-delivery rows in their admission-normalized form
    /// (the skill and template expansion both admission branches apply):
    /// the idle branch prompts them after the primary, the busy branch
    /// queues the same rows in the same order.
    fn normalized_batch_rows(
        &self,
        rows: &[super::PromptBatchRow],
        expand: bool,
    ) -> Vec<pa_agent::types::AgentMessage> {
        rows.iter()
            .map(|row| {
                let row_text = if expand {
                    let (skill_expanded, _) =
                        crate::skills::expand_skill_command(&row.text, &self.skills);
                    crate::skills::expand_prompt_template(&skill_expanded, &self.prompt_templates)
                } else {
                    row.text.clone()
                };
                user_prompt_message(&row_text, &row.images)
            })
            .collect()
    }

    /// Classify a prompt as a session command without admitting it (the same
    /// expansion-plus-grammar parse `prompt` applies). Pre-turn compaction
    /// arms stay off the session-command path (TS never reaches `_prepareForCommit`).
    pub fn classify_session_command(&self, text: &str) -> Option<SessionSlashCommand> {
        let normalized = crate::skills::expand_prompt_template(text, &self.prompt_templates);
        parse_session_command(&self.slash_commands, &normalized)
    }

    /// Prompt with images attached (the ACP prompt-capability path). Busy
    /// sessions queue the text, the images, and every batched co-delivered
    /// row together as one batch ([`PromptOutcome::Queued`]): an admitted
    /// prompt never loses its images or its batch to a queue race.
    ///
    /// # Errors
    ///
    /// Error when the prompt fails validation, the session is busy without
    /// an opt-in streaming behavior, or the agent rejects the turn.
    pub async fn prompt_with_images(
        &self,
        text: &str,
        images: Vec<pa_agent::types::ImageContent>,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        // `images.blockImages` is a privacy gate, not a routing preference: with
        // it set no image may reach ANY provider, including a session model that
        // accepts images natively (where the routing short-circuit never runs).
        // The setting is read live, like the harness switch.
        let carries_images =
            !images.is_empty() || options.batch.iter().any(|row| !row.images.is_empty());
        let blocked = carries_images
            && self
                .refinement_settings
                .as_ref()
                .is_some_and(|settings| settings.reopen().get_block_images());
        anyhow::ensure!(!blocked, "{}", super::image_gate::IMAGES_BLOCKED_MESSAGE);
        let expand = options.expand_prompt_templates.unwrap_or(true);
        // TS `_finishSubmissionNormalization` order: skill commands expand first, prompt templates
        // second; both are gated by the same policy flag.
        let (normalized, used_skills) = if expand {
            let (skill_expanded, used_skills) =
                crate::skills::expand_skill_command(text, &self.skills);
            let normalized =
                crate::skills::expand_prompt_template(&skill_expanded, &self.prompt_templates);
            (normalized, used_skills)
        } else {
            (text.to_string(), Vec::new())
        };

        if let Some(command) = parse_session_command(&self.slash_commands, &normalized) {
            return Ok(PromptOutcome::SessionCommand(command));
        }

        let state = self.agent.state().await;
        // The busy sample consults the active-run slot beside the stream
        // state (the slot is taken before `is_streaming` flips and released
        // after it clears): neither window misreads an active run as idle.
        let busy = state.is_streaming || self.agent.has_active_run();
        // The `skill_use_count` session counter counts at the admission
        // seam: an admitted user turn whose text IS a skill block counts
        // once. A pre-expanded block (the daemon expands `/skill:` before
        // admission) counts here too — the block parse carries the skill
        // identity.
        let skill_used = !used_skills.is_empty()
            || pa_types::skill_blocks::parse_skill_block(&normalized)
                .is_some_and(|block| self.skills.iter().any(|skill| skill.name == block.name));
        if skill_used {
            if let Some(telemetry) = &self.skill_telemetry {
                telemetry.note_skill_used();
            }
        }
        if let Some(mode) = crate::chisle::mode::requested_mode(&normalized) {
            self.record_chisle_mode(mode).await?;
        }
        if busy && options.streaming_behavior.is_none() {
            return Err(anyhow::Error::new(pa_agent::agent::AgentContinueError::busy(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.",
            )));
        }
        // User messages persist through the loop's `message_end` event
        // (matching TS `_processAgentEvent`); appending here too would
        // double-persist.

        if busy {
            // The queued batch still gets its dispatch-time routing
            // decision when no stream is live — the active-run slot's
            // window (`is_streaming` false, the slot still held): the
            // rows run when the slot releases (the daemon's
            // `continue_run` drain never revisits session routing), so a
            // text-only session model would silently downgrade the
            // attachments to placeholders. Arming the route now points
            // the queued rows' run at the configured image model, exactly
            // like the idle branch below; a streaming run keeps its own
            // target (the steered rows join a live episode).
            if !state.is_streaming {
                self.apply_image_model_routing(&images, &options.batch)
                    .await?;
            }
            // The busy branch queues the WHOLE delivery: the primary row
            // plus every batched co-delivered row, in delivery order, as
            // one batch — the same rows the idle branch admits — so the
            // accepted rows a busy session already persisted reach the
            // agent instead of dropping with the queueing branch.
            let mut batch = vec![user_prompt_message(&normalized, &images)];
            batch.extend(self.normalized_batch_rows(&options.batch, expand));
            match options.streaming_behavior {
                Some(StreamingBehavior::Steer) => self.agent.steer(batch),
                Some(StreamingBehavior::FollowUp) => self.agent.follow_up(batch),
                None => unreachable!("busy without a streaming behavior errors above"),
            }
            // The parked row is not a finished turn: the caller threads
            // the outcome to its settle (the daemon's delivery seat waits
            // for the running run and drains it).
            return Ok(PromptOutcome::Queued);
        }
        // The dispatch-time image-model routing decision: an
        // image-attaching batch routes to the host's configured image
        // model or fails with the actionable refusal, never silently
        // downgrading the images to placeholders.
        self.apply_image_model_routing(&images, &options.batch)
            .await?;
        // The turn's prompt messages: the deferred first-turn harness
        // digest rides first when one is due, streamed ahead of the user
        // prompt and carried on `agent_end`.
        // The drained auxiliary rows (the first-turn digest and the queued
        // next-turn rows) ride the turn's prompt AND the race fallback's
        // queued batch: a lost run slot must not lose goal context or
        // restore notices.
        let mut aux_rows: Vec<pa_agent::types::AgentMessage> = Vec::new();
        if let Some(digest_row) = self.pending_digest_prompt_row().await? {
            aux_rows.push(digest_row);
        }
        aux_rows.extend(self.take_next_turn_rows().await);
        aux_rows.extend(self.chisle_turn_row().await);
        let mut prompt_messages = aux_rows.clone();
        prompt_messages.push(user_prompt_message(&normalized, &images));
        // Each batched action contributes its user row after the
        // primary, through the same admission normalization (TS
        // normalizes each submission at queue time; this engine
        // normalizes every row at the shared admission).
        prompt_messages.extend(self.normalized_batch_rows(&options.batch, expand));
        if options.return_after_accepted {
            // `returnAfterAccepted`: this prompt never started, so its
            // route must not survive (the failure path unwinds it like
            // the plain prompt branch below).
            if let Err(error) = self
                .agent
                .prompt_until_accepted(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))
                .await
            {
                // The idle admission can still lose the run slot to a
                // starting turn: a caller that opted into a streaming
                // behavior gets the queue, never the rejection. A failure
                // of a prompt that DID start surfaces unchanged.
                if is_busy_slot_refusal(&error) {
                    if let Some(behavior) = options.streaming_behavior {
                        let mut batch = aux_rows.clone();
                        batch.push(user_prompt_message(&normalized, &images));
                        batch.extend(self.normalized_batch_rows(&options.batch, expand));
                        match behavior {
                            StreamingBehavior::Steer => self.agent.steer(batch),
                            StreamingBehavior::FollowUp => self.agent.follow_up(batch),
                        }
                        return Ok(PromptOutcome::Queued);
                    }
                }
                if !self.agent.state().await.is_streaming {
                    if let Some(router) = self.image_model_router.as_ref() {
                        (router.swap_target)(None);
                        self.agent.set_model_override(None);
                    }
                }
                return Err(error);
            }
        } else if let Err(error) = self
            .agent
            .prompt(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))
            .await
        {
            // A concurrent admission won the agent's run slot: a caller
            // that opted into a streaming behavior gets the queue (the row
            // is preserved, never rejected); a prompt that DID start and
            // failed surfaces unchanged.
            if is_busy_slot_refusal(&error) {
                if let Some(behavior) = options.streaming_behavior {
                    let mut batch = aux_rows.clone();
                    batch.push(user_prompt_message(&normalized, &images));
                    batch.extend(self.normalized_batch_rows(&options.batch, expand));
                    match behavior {
                        StreamingBehavior::Steer => self.agent.steer(batch),
                        StreamingBehavior::FollowUp => self.agent.follow_up(batch),
                    }
                    return Ok(PromptOutcome::Queued);
                }
            }
            // …while a plain prompt never started, so its route must not
            // survive. The unwind only happens while NO run streams (the
            // winner keeps its target); TS's single-threaded commit cannot
            // see this race.
            if !self.agent.state().await.is_streaming {
                if let Some(router) = self.image_model_router.as_ref() {
                    (router.swap_target)(None);
                    self.agent.set_model_override(None);
                }
            }
            return Err(error);
        }
        Ok(PromptOutcome::Prompt)
    }

    /// Queue one custom row for the next admitted turn: the row rides the
    /// turn's prompt messages ahead of the prompt's own user row.
    pub fn queue_next_turn_row(&self, message: pa_types::session::CustomMessage) {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

    /// Adopt a shared next-turn mailbox (the engine's restore-notice seam):
    /// rows a kernel boot parked before the session existed merge in, and
    /// later pushes land in the same queue: the kernel provisioner outlives
    /// the construction order, so the mailbox must cross the build boundary.
    pub fn adopt_next_turn_rows(
        &mut self,
        shared: std::sync::Arc<std::sync::Mutex<Vec<pa_types::session::CustomMessage>>>,
    ) {
        let own_rows: Vec<_> = {
            let mut own = self
                .pending_next_turn_rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            own.drain(..).collect()
        };
        {
            let mut next = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The shared mailbox is authoritative: rows parked pre-build
            // (a restore that finished during construction) come first,
            // then anything this session queued before adoption.
            next.extend(own_rows);
        }
        self.pending_next_turn_rows = shared;
    }

    /// Drain the queued next-turn rows in their stored form (the admission
    /// converts them; an admission that loses the run slot restores them
    /// untouched).
    pub(crate) fn take_next_turn_rows_raw(&self) -> Vec<pa_types::session::CustomMessage> {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// Set the Chisle mode and record it as a session entry, so a resumed
    /// session restores it. A no-op without a Chisle runtime.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub(crate) async fn record_chisle_mode(
        &self,
        mode: crate::chisle::mode::Mode,
    ) -> anyhow::Result<()> {
        let Some(chisle) = &self.chisle else {
            return Ok(());
        };
        let (custom_type, data) = chisle.set_mode(mode);
        let mut session = self.session.lock().await;
        session.append_custom_entry(custom_type, Some(data))?;
        session.flush_now()?;
        Ok(())
    }

    /// The hidden Chisle row the admitted turn owes against the live
    /// context (the rules, or their withdrawal), if any.
    async fn chisle_turn_row(&self) -> Option<pa_agent::types::AgentMessage> {
        let chisle = self.chisle.as_ref()?;
        let row = chisle.owed_row(&self.agent.state().await.messages)?;
        session_message_to_loop(&SessionAgentMessage::Custom(row))
    }

    /// Drain the queued next-turn rows: the admitting turn owns them; an
    /// empty take leaves nothing for later turns.
    pub fn take_next_turn_rows(
        &self,
    ) -> impl std::future::Future<Output = Vec<pa_agent::types::AgentMessage>> {
        std::future::ready(
            self.pending_next_turn_rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .filter_map(|row| session_message_to_loop(&SessionAgentMessage::Custom(row)))
                .collect(),
        )
    }
}
