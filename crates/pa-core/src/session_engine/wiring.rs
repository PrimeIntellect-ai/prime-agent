use super::{
    auxiliary_model, compaction, compaction_exec, image_model_routing, ipython_state, model_usage,
    provider_adapter, refine, semantic_edges, telemetry, usage_store, AgentSession, PromptBatchRow,
};

impl AgentSession {
    pub fn set_image_model_router(
        &mut self,
        router: Option<image_model_routing::ImageModelRouter>,
    ) {
        self.image_model_router = router;
    }

    pub(super) async fn apply_image_model_routing(
        &self,
        images: &[pa_agent::types::ImageContent],
        batch: &[PromptBatchRow],
    ) -> anyhow::Result<()> {
        let carries_images = !images.is_empty() || batch.iter().any(|row| !row.images.is_empty());
        self.rearm_image_model_routing(carries_images).await
    }

    /// # Errors
    ///
    /// Returns an error if the image-model router refuses the route or the
    /// resolved model fails conversion across the agent loop boundary.
    pub async fn rearm_image_model_routing(&self, carries_images: bool) -> anyhow::Result<()> {
        let Some(router) = self.image_model_router.as_ref() else {
            return Ok(());
        };
        if !self.agent.state().await.is_streaming {
            (router.swap_target)(None);
            self.agent.set_model_override(None);
        }
        let live_level =
            provider_adapter::model_thinking_level(self.agent.state().await.thinking_level);
        let route = (router.decide)(carries_images, live_level).map_err(anyhow::Error::msg)?;
        let Some(resolved) = route.as_ref() else {
            (router.swap_target)(None);
            self.agent.set_model_override(None);
            return Ok(());
        };
        (router.swap_target)(Some(resolved));
        let Some(agent_model) =
            crate::session_engine::provider_adapter::json_round_trip(&resolved.model)
        else {
            (router.swap_target)(None);
            self.agent.set_model_override(None);
            return Err(anyhow::anyhow!("model conversion failed"));
        };
        self.agent
            .set_model_override(Some(pa_agent::agent::AgentModelOverride {
                model: agent_model,
                thinking_level: crate::session_engine::provider_adapter::map_thinking_level(
                    resolved.thinking_level,
                ),
            }));
        Ok(())
    }

    pub fn set_compaction_settings(&self, settings: compaction::CompactionSettings) {
        *self
            .compaction
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        let mut settings = self
            .compaction
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settings.enabled = enabled;
    }

    pub fn set_auxiliary_model_context(&mut self, context: auxiliary_model::AuxiliaryModelContext) {
        self.auxiliary_model = Some(context);
    }

    pub fn set_skills(&mut self, skills: Vec<crate::skills::Skill>) {
        self.skills = skills;
    }

    pub fn set_skill_telemetry(&mut self, telemetry: std::sync::Arc<telemetry::SessionTelemetry>) {
        self.skill_telemetry = Some(telemetry);
    }

    pub fn set_usage_store(&mut self, store: std::sync::Arc<dyn usage_store::UsageStore>) {
        self.usage_store = store;
    }

    pub async fn record_model_usage(&self, usage: Option<model_usage::ModelUsage>) {
        let Some(usage) = usage else {
            return;
        };
        let session = std::sync::Arc::clone(&self.session);
        let store = std::sync::Arc::clone(&self.usage_store);
        let recording = tokio::spawn(async move {
            let session_id = session.lock().await.get_session_id().to_string();
            if let Err(error) = store.append_model_usage(session_id, usage).await {
                eprintln!("pa-core: model usage row not persisted: {error}");
            }
        });
        if let Err(error) = recording.await {
            eprintln!("pa-core: model usage recording task failed: {error}");
        }
    }

    pub fn set_auto_refine(&mut self, allowed: bool, gates: refine::AutoRefineGates) {
        self.auto_refine_allowed = allowed;
        self.auto_refine = gates;
    }

    pub fn set_agent_dir(&mut self, agent_dir: std::path::PathBuf) {
        self.agent_dir = Some(agent_dir);
    }

    pub fn set_kernel_state_probe(
        &mut self,
        probe: Option<std::sync::Arc<dyn ipython_state::CompactionKernelProbe>>,
    ) {
        self.kernel_state = probe;
    }

    /// # Panics
    ///
    /// Panics when the sink slot's mutex is poisoned.
    pub fn set_compaction_summary_sink(&self, sink: compaction_exec::SummaryDeltaSink) {
        *self
            .compaction_summary_sink
            .lock()
            .expect("compaction summary sink lock") = Some(sink);
    }

    pub fn auto_refine_allowed(&self) -> bool {
        self.auto_refine_allowed && self.harness_refinements_enabled()
    }

    pub fn auto_refine_gates(&self) -> refine::AutoRefineGates {
        self.auto_refine
    }

    pub fn auto_compaction_enabled(&self) -> bool {
        self.compaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }

    pub fn compaction_settings(&self) -> compaction::CompactionSettings {
        let mut resolved = *self
            .compaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(context) = &self.auxiliary_model {
            resolved.threshold_percent =
                crate::settings::SettingsManager::create(&context.cwd, &context.agent_dir)
                    .get_compaction_threshold_percent();
        }
        resolved
    }

    pub fn set_semantic_edges(
        &self,
        recorder: Option<std::sync::Arc<semantic_edges::SemanticEdgeRecorder>>,
    ) {
        *self
            .semantic_edges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = recorder;
    }

    #[must_use]
    pub fn semantic_edges(&self) -> Option<std::sync::Arc<semantic_edges::SemanticEdgeRecorder>> {
        self.semantic_edges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_side_question_stream_fn(&self, stream_fn: pa_agent::stream::StreamFn) {
        *self
            .side_question_stream_fn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(stream_fn);
    }

    #[must_use]
    pub fn side_question_stream_fn(&self) -> Option<pa_agent::stream::StreamFn> {
        self.side_question_stream_fn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
