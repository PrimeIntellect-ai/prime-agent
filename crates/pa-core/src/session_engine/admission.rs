use super::slash_commands::parse_session_command;
use super::{
    session_message_to_loop, user_prompt_message, AgentSession, PromptOptions, PromptOutcome,
    SessionAgentMessage, SessionSlashCommand, StreamingBehavior,
};

fn is_busy_slot_refusal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<pa_agent::agent::AgentContinueError>()
        .is_some_and(|error| error.code == pa_agent::agent::AgentContinueErrorCode::Busy)
}

impl AgentSession {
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

    /// # Errors
    ///
    /// Error when the session is busy, the digest capture fails, or the
    /// agent rejects the prompt.
    pub async fn prompt_injected_message(
        &self,
        message: &pa_types::session::CustomMessage,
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
        let custom_row = session_message_to_loop(&SessionAgentMessage::Custom(message.clone()))
            .ok_or_else(|| anyhow::anyhow!("injected custom message conversion failed"))?;
        self.apply_image_model_routing(&[], &[]).await?;
        prompt_messages.push(custom_row);
        if let Err(error) = self
            .agent
            .prompt(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))
            .await
        {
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

    /// # Errors
    ///
    /// Error when the digest capture fails or the agent rejects the prompt;
    /// a busy session never errors here (the behavior queues instead).
    pub async fn prompt_injected_message_with_behavior(
        &self,
        message: &pa_types::session::CustomMessage,
        behavior: StreamingBehavior,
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
        if state.is_streaming || self.agent.has_active_run() {
            queue_row(behavior)?;
            return Ok(PromptOutcome::Queued);
        }
        match self.prompt_injected_message(message).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                if is_busy_slot_refusal(&error) {
                    queue_row(behavior)?;
                    return Ok(PromptOutcome::Queued);
                }
                Err(error)
            }
        }
    }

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

    pub fn classify_session_command(&self, text: &str) -> Option<SessionSlashCommand> {
        let normalized = crate::skills::expand_prompt_template(text, &self.prompt_templates);
        parse_session_command(&self.slash_commands, &normalized)
    }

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
            return Ok(PromptOutcome::Queued);
        }
        self.apply_image_model_routing(&images, &options.batch)
            .await?;
        let mut aux_rows: Vec<pa_agent::types::AgentMessage> = Vec::new();
        if let Some(digest_row) = self.pending_digest_prompt_row().await? {
            aux_rows.push(digest_row);
        }
        aux_rows.extend(self.take_next_turn_rows().await);
        let mut prompt_messages = aux_rows.clone();
        prompt_messages.push(user_prompt_message(&normalized, &images));
        prompt_messages.extend(self.normalized_batch_rows(&options.batch, expand));
        if options.return_after_accepted {
            if let Err(error) = self
                .agent
                .prompt_until_accepted(pa_agent::agent::AgentPromptInput::Messages(prompt_messages))
                .await
            {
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

    pub fn queue_next_turn_row(&self, message: pa_types::session::CustomMessage) {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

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
            next.extend(own_rows);
        }
        self.pending_next_turn_rows = shared;
    }

    pub(crate) fn take_next_turn_rows_raw(&self) -> Vec<pa_types::session::CustomMessage> {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }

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
