use super::*;

impl AgentSessionEngine {
    pub(crate) fn cwd(&self) -> std::path::PathBuf {
        self.cwd.read().expect("engine cwd lock").clone()
    }

    /// Expand a `/skill:<name>` submission against the core session
    /// (built here when needed); non-skill inputs and build failures
    /// pass through unchanged.
    pub(crate) fn expand_skill_submission(&self, text: &str) -> String {
        // The floor keys on the ORIGINAL invocation's shape, not the
        // expanded parse: a skill body can contain a close tag plus a
        // `\n\n` tail that parses as a trailing user message.
        let bare_invocation = pa_types::slash_commands::parse_slash_command(text)
            .is_some_and(|(name, args)| name.starts_with("skill:") && args.trim().is_empty());
        let Ok(model) = self.resolve_model() else {
            return text.to_string();
        };
        if let Err(error) = self.ensure_core_session(&model) {
            eprintln!("skill submission expansion skipped: session build failed: {error:#}");
            return text.to_string();
        }
        let expanded = self.runtime.block_on(async {
            let guard = self.session.lock().await;
            match guard.as_deref() {
                Some(engine) => engine.expand_skill_submission(text),
                None => text.to_string(),
            }
        });
        if bare_invocation && pa_types::skill_blocks::parse_skill_block(&expanded).is_some() {
            return format!("{expanded}\n\n{BARE_SKILL_INVOCATION_INSTRUCTION}");
        }
        expanded
    }

    /// Session-scoped kernel shell activity; never builds a new session/kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when no session kernel is running or its own
    /// shell-activity call fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        let engine = self
            .session
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        engine.bash_activity(action, activity_id, lines).await
    }

    /// One factory activity over this session's kernel (the `/factory`
    /// view's lane). Only the machines page's drill-in (`library` with a
    /// machine name; the worker answers the list itself) builds the core
    /// session (like a prompt read), so the session can start its kernel;
    /// every other action never builds one.
    ///
    /// # Errors
    ///
    /// Returns an error when the `library` read cannot build the session,
    /// no session kernel is running ("Kernel is not running"), the
    /// preflight fails, or the kernel's own factory activity call fails.
    pub async fn factory_activity(
        &self,
        action: &str,
        run_id: Option<&str>,
        spec_id: Option<&str>,
        timeout_ms: Option<u64>,
        entry: Option<&Value>,
        instance: Option<&Value>,
    ) -> anyhow::Result<Value> {
        if action == "library" {
            let model = self.resolve_model()?;
            self.ensure_core_session_async(&model).await?;
        }
        let engine = self
            .session
            .lock()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!(pa_types::daemon::KERNEL_NOT_RUNNING_MESSAGE))?;
        engine
            .factory_activity(action, run_id, spec_id, timeout_ms, entry, instance)
            .await
    }

    /// Execute one session slash command against the built session:
    /// resolve the model, build on first use, then run the pa-core
    /// executor.
    pub(crate) fn execute_session_command(
        &self,
        command: &pa_core::session_engine::slash_commands::SessionSlashCommand,
        images: &[pa_agent::types::ImageContent],
        compaction_abort: Option<&pa_agent::abort::AbortSignal>,
    ) -> anyhow::Result<SessionCommandExecution> {
        // `/refine` is the refinement child's command (fire-and-wake): the
        // planning spawn returns immediately and the child's proposal applies
        // when it settles. Only the mechanical rollback runs inline
        // through the base executor.
        if command.name == "refine" {
            let options = pa_core::session_engine::slash_commands::parse_refine_command_options(
                &command.args,
            )
            .map_err(|error| anyhow::anyhow!(error))?;
            if options.rollback_id.is_none() {
                return self.execute_refine_session_command(command);
            }
        }
        let model = self.session_model()?;
        self.ensure_core_session(&model)?;
        let (model, api_key) = self.resolve_request_target(model);
        let mut autonomous = self.autonomous.blocking_lock();
        let mut params = SessionCommandParams {
            model: &model,
            compaction_abort,
            api_key,
            autonomous: &mut autonomous,
        };
        // The lock covers the clone only: the command below can run a summarizer call, so the
        // mutex must not ride it.
        let core = self
            .session
            .blocking_lock()
            .clone()
            .expect("session built by ensure_core_session");
        let execution = self
            .runtime
            .block_on(async { execute_session_command(&core, &mut params, command, images).await });
        self.autonomous_enabled.store(
            params.autonomous.enabled,
            std::sync::atomic::Ordering::Release,
        );
        Ok(execution)
    }

    /// `/refine` without a rollback: spawn the refinement child and return
    /// immediately — the child's proposal applies when it settles, and the
    /// apply emits the durable rows and the completion event.
    fn execute_refine_session_command(
        &self,
        command: &pa_core::session_engine::slash_commands::SessionSlashCommand,
    ) -> anyhow::Result<SessionCommandExecution> {
        use pa_core::session_engine::refine::RefinementSource;
        use pa_core::session_engine::session_commands::{
            session_command_echo_row, slash_command_result,
        };

        let options =
            pa_core::session_engine::slash_commands::parse_refine_command_options(&command.args)
                .map_err(|error| anyhow::anyhow!(error))?;
        let refine_options = pa_core::session_engine::refine::RefineOptions {
            global: options.global,
            instructions: options.instructions,
            rollback_id: options.rollback_id,
        };
        let child_id = self.spawn_refinement_child(refine_options, RefinementSource::User)?;
        let content =
            format!("Refinement child spawned ({child_id}); its reply applies on arrival.");
        let row = slash_command_result(command, content, true, "info", None, false);
        Ok(SessionCommandExecution {
            // The host skips the first row as the echo it already emitted:
            // the spawn result rides after it.
            messages: vec![session_command_echo_row(command), row],
            compaction: None,
            compaction_skipped: None,
            compaction_aborted: false,
            continuation_message: None,
            error: None,
            pending_refinement: None,
        })
    }

    /// The current explicit selection (create-config flags over the
    /// process fallback). `pub(crate)`: the image-route probe reads the
    /// create-config key pin.
    pub(crate) fn current_selection(&self) -> EngineModelSelection {
        self.selection.read().expect("model selection lock").clone()
    }
}
