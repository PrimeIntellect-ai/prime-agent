//! Image-model routing for dispatched turns (`settings.imageModel`): a
//! batch attaching image blocks runs on the configured image model while
//! the session model keeps identifying the session; an unusable reference
//! fails the turn with the actionable refusal — nothing silently
//! downgrades the images.

use pa_core::session_engine::provider_adapter::{
    json_round_trip, map_thinking_level, ProviderTarget,
};

use crate::agent_engine::AgentSessionEngine;

/// The routed image-model serving state for one dispatched episode: the
/// image model serves while the session model keeps identifying the session.
#[derive(Clone)]
pub(crate) struct ImageRoute {
    /// The stream's provider target for the episode (the image model, its
    /// resolved key, and the session tier clamped for it).
    pub(crate) target: ProviderTarget,
    /// The agent's per-run override (the image model + the session thinking
    /// level clamped for it) feeding the loop config.
    pub(crate) agent_override: pa_agent::agent::AgentModelOverride,
    /// The session's serving target captured at the first swap: the
    /// episode-settle restore writes it back when the fresh recompute
    /// cannot run.
    pub(crate) session_target: Option<ProviderTarget>,
}

impl AgentSessionEngine {
    /// The routing decision for one dispatched turn batch: `Ok(None)` when
    /// the batch does not route (no images, a vision session model, or
    /// `images.blockImages`); `Err` is the actionable refusal.
    pub(crate) fn resolve_image_turn_route(
        &self,
        carries_images: bool,
    ) -> anyhow::Result<Option<pa_core::models::ResolvedImageModel>> {
        if !carries_images {
            return Ok(None);
        }
        let session_model = self.session_model()?;
        let settings =
            pa_core::settings::SettingsManager::create(self.cwd(), &self.config.agent_dir);
        let image_model_reference = settings.get_image_model();
        let block_images = settings.get_block_images();
        let auth = pa_core::auth::AuthStorage::create(&self.config.agent_dir);
        let mut registry =
            pa_core::models::ModelRegistry::create(auth, self.config.agent_dir.join("models.json"));
        let available: Vec<pa_types::ai::Model> =
            registry.get_available().into_iter().cloned().collect();
        // Route acceptance uses the same resolved-auth result the arm
        // installs: a provider can be signed in while its key resolution
        // still fails, and a route accepted on the status probe alone
        // would arm an unauthenticated target. Keyed (provider, id): one
        // provider's authenticated row must not vouch for another
        // provider's same-id model.
        let resolvable_auth: std::collections::HashSet<(String, String)> = available
            .iter()
            .filter(|model| {
                registry
                    .get_api_key_and_headers(model, model.headers.as_ref())
                    .ok
            })
            .map(|model| (model.provider.clone(), model.id.clone()))
            .collect();
        let route = pa_core::models::resolve_image_model_override(
            &pa_core::models::ImageModelRoutingInputs {
                session_model: &session_model,
                thinking_level: self.effective_thinking(),
                service_tier: *self.service_tier.read().expect("service tier lock"),
                image_model_reference: image_model_reference.as_deref(),
                available_models: &available,
                // Keyed (provider, id): one provider's authenticated row must
                // not vouch for another provider's same-id model.
                has_configured_auth: &|model| {
                    self.selection_api_key_for(&model.provider).is_some()
                        || resolvable_auth.contains(&(model.provider.clone(), model.id.clone()))
                },
                block_images,
            },
        )
        .map_err(anyhow::Error::msg)?;
        Ok(route)
    }

    /// Arm (or clear) the dispatched batch's image-model route: the
    /// resolved image model becomes the episode's serving target, applied
    /// at every model-turn attempt; a text-only session model with an
    /// unusable or missing `settings.imageModel` returns the refusal.
    pub(crate) fn arm_image_turn_route(&self, carries_images: bool) -> Result<(), String> {
        // The lock spans the route's auth resolution and its publication:
        // a `/reload` in between would refresh a route the arm then
        // overwrites with the older pair.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route = self
            .resolve_image_turn_route(carries_images)
            .map_err(|error| format!("{error:#}"))?;
        let route = match route {
            Some(resolved) => {
                // The daemon's model allowlist is fail-closed on every
                // model the session runs on: a routed image model excluded
                // by `allowedModels` must not bypass it.
                let selector = format!("{}/{}", resolved.model.provider, resolved.model.id);
                let allowlist = crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir);
                if let Err(refusal) = crate::model_allowlist::assert_allowed(&allowlist, &selector)
                {
                    self.note_model_refused("image_route", &selector);
                    return Err(format!("{refusal:#}"));
                }
                Some(resolved)
            }
            None => None,
        };
        let armed = match route {
            Some(resolved) => {
                let agent_model = json_round_trip(&resolved.model)
                    .ok_or_else(|| "model conversion failed".to_string())?;
                Some(ImageRoute {
                    // The daemon's stream re-resolves request auth per
                    // provider call; the slot's auth half is
                    // write-only, so the route's target carries the
                    // model and the tier only.
                    target: ProviderTarget {
                        service_tier: resolved.service_tier,
                        api_key: None,
                        model: resolved.model.clone(),
                        headers: None,
                    },
                    agent_override: pa_agent::agent::AgentModelOverride {
                        thinking_level: map_thinking_level(resolved.thinking_level),
                        model: agent_model,
                    },
                    // Captured at the first swap in
                    // [`Self::apply_armed_image_route`].
                    session_target: None,
                })
            }
            None => None,
        };
        *self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = armed;
        Ok(())
    }

    /// Whether an injected custom row attaches image blocks: injected
    /// rows route like user turns.
    pub(crate) fn custom_message_carries_images(
        message: &pa_types::session::CustomMessage,
    ) -> bool {
        match &message.content {
            pa_types::ai::UserContent::Blocks(blocks) => blocks
                .iter()
                .any(|block| matches!(block, pa_types::ai::UserContentBlock::Image(_))),
            pa_types::ai::UserContent::Text(_) => false,
        }
    }

    /// Apply the armed route to a model turn (after the session build, so
    /// the build-time target cannot clobber it): the provider target and
    /// the agent's per-run override swap to the routed image model.
    ///
    /// The route lock is held through the slot write: the capture and
    /// its install are one critical section, never overtaken by an older
    /// clone of this route installing itself after the capture.
    pub(crate) fn apply_armed_image_route(&self, agent: &std::sync::Arc<pa_agent::agent::Agent>) {
        // The lock spans the session-target capture AND the route
        // install, fencing them against the clear's take-and-restore:
        // both run under the same lock, so whichever runs last leaves
        // the newest target standing.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut slot = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(route) = slot.as_mut() else {
            return;
        };
        // The first swap of the episode captures the session target it
        // replaces (the later builds re-write the slot with the session
        // model).
        if route.session_target.is_none() {
            route
                .session_target
                .clone_from(&self.provider_target.read().expect("provider target lock"));
        }
        let route = route.clone();
        agent.set_model_override(Some(route.agent_override));
        *self.provider_target.write().expect("provider target lock") = Some(route.target);
    }

    /// Switch the serving target and per-run agent override to a failover
    /// candidate while an image-model route is armed, keeping the route's
    /// service-tier clamp for `next`. Returns `Ok(None)` when no route is
    /// armed. Caller holds `self.reload_lock`.
    pub(crate) fn install_armed_route_failover_target(
        &self,
        next: &pa_types::ai::Model,
        agent: &std::sync::Arc<pa_agent::agent::Agent>,
        clamped_thinking: pa_types::ai::ModelThinkingLevel,
    ) -> anyhow::Result<Option<ImageRoute>> {
        let slot = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(route) = slot.as_ref() else {
            return Ok(None);
        };
        let agent_model =
            json_round_trip(next).ok_or_else(|| anyhow::anyhow!("model conversion failed"))?;
        let service_tier = match *self.service_tier.read().expect("service tier lock") {
            Some(pa_types::ai::ServiceTier::Priority)
                if !pa_types::ai::supports_fast_mode(next) =>
            {
                Some(pa_types::ai::ServiceTier::Default)
            }
            other => other,
        };
        agent.set_model_override(Some(pa_agent::agent::AgentModelOverride {
            thinking_level: map_thinking_level(clamped_thinking),
            model: agent_model,
        }));
        // The daemon's stream re-resolves request auth per provider call;
        // the slot's auth half is write-only here.
        *self.provider_target.write().expect("provider target lock") = Some(ProviderTarget {
            service_tier,
            api_key: None,
            model: next.clone(),
            headers: None,
        });
        Ok(Some(route.clone()))
    }

    /// Restore the armed route's original target and per-run agent override
    /// after a failover episode settles. Returns `None` when no route is
    /// armed. Caller holds `self.reload_lock`.
    pub(crate) fn restore_armed_route_target(
        &self,
        agent: &std::sync::Arc<pa_agent::agent::Agent>,
    ) -> Option<ImageRoute> {
        let slot = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route = slot.as_ref()?.clone();
        agent.set_model_override(Some(route.agent_override.clone()));
        *self.provider_target.write().expect("provider target lock") = Some(route.target.clone());
        Some(route)
    }

    /// Clear the armed route and restore the session's serving target (a
    /// fresh model resolution, so a mid-episode model switch is honored):
    /// the next dispatched batch re-evaluates the routing against it.
    pub(crate) fn clear_image_route(&self) {
        // The lock spans the route take AND the clear's install: the
        // apply's capture-and-install runs under the same lock, so a
        // clear that took the route first can never be overtaken by an
        // apply installing a stale capture afterward — whichever runs
        // last leaves the newest target standing. This runs on the turn's
        // blocking thread (the worker parks the turn there), so the
        // synchronous resolution never touches an async executor worker.
        let _reload_serialized = self
            .reload_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route = self
            .image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(route) = route else {
            return;
        };
        // The agent override clears even when the session target cannot be
        // rebuilt: the next run must not silently serve on the routed
        // image model (a stale pin beats a leftover routed image target).
        if let Some(handles) = self.built_handles() {
            handles.turn_agent.set_model_override(None);
        }
        // The cleared slot returns to the CURRENT session state: the
        // freshly resolved model (a mid-episode switch is honored); the
        // daemon's stream re-resolves request auth per provider call, so
        // the restored target carries the model and the tier only. The
        // captured session target only backs a resolution that cannot
        // rebuild the model at all.
        let mut target = match self.resolve_model() {
            Ok(model) => Some(ProviderTarget {
                service_tier: *self.service_tier.read().expect("service tier lock"),
                api_key: None,
                headers: None,
                model,
            }),
            Err(_) => route.session_target,
        };
        if let Some(target) = target.take() {
            *self.provider_target.write().expect("provider target lock") = Some(target);
        }
    }

    /// Whether an image-model route is armed for the running episode (the
    /// failover primary capture keys off it: a routed episode's failover
    /// restores the routed target).
    pub(crate) fn armed_image_route(&self) -> Option<ImageRoute> {
        self.image_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_engine::AgentEngineConfig;
    use crate::engine::SessionEngine as _;
    use crate::engine::{EngineEvent, EngineModelSelection, PromptRequest};

    fn write_image_pair_models_json(agent_dir: &std::path::Path, api: &str) {
        std::fs::create_dir_all(agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            serde_json::json!({
                "providers": {
                    "battery": {
                        "api": api,
                        "baseUrl": "http://127.0.0.1:9",
                        "apiKey": "sk-battery",
                        "models": [
                            {
                                "id": "mock-1",
                                "name": "Mock 1",
                                "api": api,
                                "contextWindow": 128_000,
                                "maxTokens": 4096
                            },
                            {
                                "id": "mock-vision",
                                "name": "Mock Vision",
                                "api": api,
                                "contextWindow": 128_000,
                                "maxTokens": 4096,
                                "input": ["text", "image"]
                            }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    fn write_image_settings(dir: &std::path::Path, settings: &serde_json::Value) {
        std::fs::create_dir_all(dir.join("agent")).unwrap();
        std::fs::write(
            dir.join("agent").join("settings.json"),
            settings.to_string(),
        )
        .unwrap();
    }

    /// The engine battery pair: models.json with the text-only session
    /// model pinned by the create config and the vision image model.
    fn image_route_engine(
        dir: &std::path::Path,
        settings: &serde_json::Value,
        api: &str,
    ) -> std::sync::Arc<AgentSessionEngine> {
        let agent_dir = dir.join("agent");
        write_image_pair_models_json(&agent_dir, api);
        write_image_settings(dir, settings);
        let engine = AgentSessionEngine::new(AgentEngineConfig {
            cwd: dir.to_path_buf(),
            agent_dir,
            provider: None,
            model: None,
            api_key: None,
            thinking: None,
            session_dir: None,
            session_file: None,
            faux_script: None,
            supervisor_link: None,
            telemetry_disabled: None,
            cron_store: None,
            queued_steering_probe: None,
        })
        .unwrap();
        let engine = std::sync::Arc::new(engine);
        // The worker registers the engine's own arc: the live-auth
        // resolver upgrades it per provider call.
        engine.register_arc();
        engine.configure_model(EngineModelSelection {
            provider: Some("battery".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
        });
        engine
    }

    fn one_image() -> Vec<pa_agent::types::ImageContent> {
        vec![pa_agent::types::ImageContent {
            data: "aGk=".to_string(),
            mime_type: "image/png".to_string(),
        }]
    }

    #[test]
    fn image_route_resolves_the_configured_image_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(
            dir.path(),
            &serde_json::json!({ "imageModel": "battery/mock-vision" }),
            "mock-battery",
        );
        let route = engine
            .resolve_image_turn_route(true)
            .expect("the configured reference routes");
        let route = route.expect("the text-only session model routes");
        assert_eq!(route.model.id, "mock-vision");
        assert_eq!(route.model.provider, "battery");
        let none = engine
            .resolve_image_turn_route(false)
            .expect("image-free batches stay on the session model");
        assert!(none.is_none());
    }

    #[test]
    fn image_route_refusals_name_the_setting() {
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(dir.path(), &serde_json::json!({}), "mock-battery");
        let error = engine
            .resolve_image_turn_route(true)
            .expect_err("no imageModel configured");
        assert!(
            format!("{error}").contains("does not accept image input"),
            "{error}"
        );
        assert!(format!("{error}").contains("battery/mock-1"), "{error}");
        assert!(
            format!("{error}").contains("Set imageModel in settings.json"),
            "{error}"
        );
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(
            dir.path(),
            &serde_json::json!({ "imageModel": "nope/nothere" }),
            "mock-battery",
        );
        let error = engine
            .resolve_image_turn_route(true)
            .expect_err("the reference must resolve");
        assert!(
            format!("{error}").contains("could not be resolved"),
            "{error}"
        );
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(
            dir.path(),
            &serde_json::json!({
                "imageModel": "battery/mock-vision",
                "images": { "blockImages": true }
            }),
            "mock-battery",
        );
        let none = engine
            .resolve_image_turn_route(true)
            .expect("blocked images disable routing");
        assert!(none.is_none());
    }

    /// The end-to-end routed episode: the settled assistant row tags the
    /// image model, and the settle restores the session target (TS: the
    /// next dispatch re-evaluates the routing).
    #[test]
    fn image_turn_serves_on_the_image_model_and_restores() {
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                provider: Some("battery".to_string()),
                models: Some(vec![
                    pa_ai::faux::FauxModelDefinition {
                        id: "mock-1".to_string(),
                        name: Some("Mock 1".to_string()),
                        reasoning: Some(false),
                        input: Some(vec![pa_types::ai::ModelInput::Text]),
                        cost: None,
                        context_window: Some(128_000),
                        max_tokens: Some(4096),
                    },
                    pa_ai::faux::FauxModelDefinition {
                        id: "mock-vision".to_string(),
                        name: Some("Mock Vision".to_string()),
                        reasoning: Some(false),
                        input: Some(vec![
                            pa_types::ai::ModelInput::Text,
                            pa_types::ai::ModelInput::Image,
                        ]),
                        cost: None,
                        context_window: Some(128_000),
                        max_tokens: Some(4096),
                    },
                ]),
                ..Default::default()
            });
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                "vision reply",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(
            dir.path(),
            &serde_json::json!({ "imageModel": "battery/mock-vision" }),
            &registration.api,
        );
        let mut events = Vec::new();
        engine.run_prompt(
            0,
            PromptRequest {
                batch: Vec::new(),
                images: one_image(),
                message: "describe this".to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );
        let turn_end = events
            .iter()
            .find_map(|event| match event {
                EngineEvent::TurnEnd { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("the routed turn settled");
        // The routed run's assistant row tags the image model that served
        // it (attribution follows the override model, never the session
        // model).
        assert_eq!(turn_end["model"], serde_json::json!("mock-vision"));
        assert_eq!(turn_end["provider"], serde_json::json!("battery"));
        assert_eq!(engine.session_model().unwrap().id, "mock-1");
        let agent = engine
            .built_handles()
            .expect("session built by the routed turn")
            .turn_agent
            .clone();
        assert!(agent.model_override().is_none());
        registration.unregister();
    }

    #[test]
    fn image_turn_without_image_model_fails_with_the_refusal() {
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                provider: Some("battery".to_string()),
                models: Some(vec![pa_ai::faux::FauxModelDefinition {
                    id: "mock-1".to_string(),
                    name: Some("Mock 1".to_string()),
                    reasoning: Some(false),
                    input: Some(vec![pa_types::ai::ModelInput::Text]),
                    cost: None,
                    context_window: Some(128_000),
                    max_tokens: Some(4096),
                }]),
                ..Default::default()
            });
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                "should not run",
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        let dir = tempfile::TempDir::new().unwrap();
        let engine = image_route_engine(dir.path(), &serde_json::json!({}), &registration.api);
        let mut events = Vec::new();
        engine.run_prompt(
            0,
            PromptRequest {
                batch: Vec::new(),
                images: one_image(),
                message: "describe this".to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );
        let refusal = events
            .iter()
            .find_map(|event| match event {
                EngineEvent::Done(Err(error)) => Some(error.clone()),
                _ => None,
            })
            .expect("the turn fails at dispatch");
        assert!(refusal.contains("does not accept image input"), "{refusal}");
        assert!(
            refusal.contains("Set imageModel in settings.json"),
            "{refusal}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, EngineEvent::TurnEnd { .. })),
            "the refused turn produced no model turn"
        );
        registration.unregister();
    }

    /// Routed image-model failover must send the backup retry to the
    /// candidate provider (never re-pinning `route.target`), clamp the
    /// candidate's service tier, settle with the backup's attribution, and
    /// leave the session model untouched.
    #[test]
    fn routed_image_failover_serves_retry_on_backup_provider_and_restores() {
        let vision_def = || pa_ai::faux::FauxModelDefinition {
            id: "mock-vision".to_string(),
            name: Some("Mock Vision".to_string()),
            reasoning: Some(false),
            input: Some(vec![
                pa_types::ai::ModelInput::Text,
                pa_types::ai::ModelInput::Image,
            ]),
            cost: None,
            context_window: Some(128_000),
            max_tokens: Some(4096),
        };
        let battery_a =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                provider: Some("battery-a".to_string()),
                models: Some(vec![
                    pa_ai::faux::FauxModelDefinition {
                        id: "mock-1".to_string(),
                        name: Some("Mock 1".to_string()),
                        reasoning: Some(false),
                        input: Some(vec![pa_types::ai::ModelInput::Text]),
                        cost: None,
                        context_window: Some(128_000),
                        max_tokens: Some(4096),
                    },
                    vision_def(),
                ]),
                ..Default::default()
            });
        let battery_b =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                provider: Some("battery-b".to_string()),
                models: Some(vec![vision_def()]),
                ..Default::default()
            });
        let retryable_failure = || {
            pa_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(|_, _, _, _| {
                Err("429 rate limited".to_string())
            }))
        };
        battery_a.set_responses(vec![
            retryable_failure(),
            retryable_failure(),
            retryable_failure(),
            retryable_failure(),
        ]);
        let backup_seen_tier = std::sync::Arc::new(std::sync::Mutex::new(None));
        let backup_seen_tier_cb = std::sync::Arc::clone(&backup_seen_tier);
        battery_b.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
            std::sync::Arc::new(move |_, options, _, _| {
                *backup_seen_tier_cb.lock().unwrap() = options.and_then(|opts| opts.service_tier);
                Ok(pa_ai::faux::faux_assistant_text_message(
                    "backup vision reply",
                    pa_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            }),
        )]);
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            serde_json::json!({
                "providers": {
                    "battery-a": {
                        "api": battery_a.api,
                        "baseUrl": "http://127.0.0.1:9",
                        "apiKey": "sk-battery-a",
                        "models": [
                            {
                                "id": "mock-1",
                                "name": "Mock 1",
                                "api": battery_a.api,
                                "contextWindow": 128_000,
                                "maxTokens": 4096
                            },
                            {
                                "id": "mock-vision",
                                "name": "Mock Vision",
                                "api": battery_a.api,
                                "contextWindow": 128_000,
                                "maxTokens": 4096,
                                "input": ["text", "image"]
                            }
                        ]
                    },
                    "battery-b": {
                        "api": battery_b.api,
                        "baseUrl": "http://127.0.0.1:9",
                        "apiKey": "sk-battery-b",
                        "models": [
                            {
                                "id": "mock-vision",
                                "name": "Mock Vision",
                                "api": battery_b.api,
                                "contextWindow": 128_000,
                                "maxTokens": 4096,
                                "input": ["text", "image"]
                            }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        write_image_settings(
            dir.path(),
            &serde_json::json!({
                "imageModel": "battery-a/mock-vision",
                "retry": {
                    "enabled": true,
                    "maxRetries": 1,
                    "baseDelayMs": 1,
                    "failover": {
                        "enabled": true,
                        "maxRetries": 1,
                        "baseDelayMs": 1
                    }
                }
            }),
        );
        let engine = std::sync::Arc::new(
            AgentSessionEngine::new(AgentEngineConfig {
                cwd: dir.path().to_path_buf(),
                agent_dir,
                provider: None,
                model: None,
                api_key: None,
                thinking: None,
                session_dir: None,
                session_file: None,
                faux_script: None,
                supervisor_link: None,
                telemetry_disabled: Some(true),
                cron_store: None,
                queued_steering_probe: None,
            })
            .unwrap(),
        );
        engine.register_arc();
        engine.configure_model(EngineModelSelection {
            provider: Some("battery-a".to_string()),
            model: Some("mock-1".to_string()),
            api_key: None,
            thinking: None,
        });
        engine.configure_service_tier(Some(pa_types::ai::ServiceTier::Priority));

        let mut events = Vec::new();
        engine.run_prompt(
            0,
            PromptRequest {
                batch: Vec::new(),
                images: one_image(),
                message: "describe this".to_string(),
                source: "user".to_string(),
                agent_message_id: None,
                custom_message: None,
            },
            &|| false,
            &mut |event| {
                events.push(event);
                true
            },
        );

        assert_eq!(
            battery_a.call_count(),
            2,
            "primary image provider should receive initial + 1 quick retry only"
        );
        assert_eq!(
            battery_b.call_count(),
            1,
            "backup image provider must serve the failover retry"
        );
        assert_eq!(
            *backup_seen_tier.lock().unwrap(),
            Some(pa_types::ai::ServiceTier::Default),
            "priority tier must clamp to default for a backup image candidate without fast mode"
        );
        let backup_start =
            events
                .iter()
                .find_map(|event| match event {
                    EngineEvent::AutoRetryStart {
                        delay_ms,
                        reason:
                            pa_core::session_engine::auto_retry::RetryStartReason::Backup {
                                backup_model,
                            },
                        ..
                    } => Some((*delay_ms, backup_model.clone())),
                    _ => None,
                })
                .expect("backup retry start event");
        assert_eq!(backup_start, (0, "battery-b/mock-vision".to_string()));
        let retry_end = events
            .iter()
            .rev()
            .find_map(|event| match event {
                EngineEvent::AutoRetryEnd {
                    success,
                    restored_model,
                    ..
                } => Some((*success, restored_model.clone())),
                _ => None,
            })
            .expect("auto_retry_end event");
        assert_eq!(retry_end, (true, Some("battery-a/mock-vision".to_string())));
        let turn_end = events
            .iter()
            .rev()
            .find_map(|event| match event {
                EngineEvent::TurnEnd { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("the routed turn settled");
        assert_eq!(turn_end["stopReason"], serde_json::json!("stop"));
        assert_eq!(turn_end["provider"], serde_json::json!("battery-b"));
        assert_eq!(turn_end["model"], serde_json::json!("mock-vision"));
        assert_eq!(engine.session_model().unwrap().id, "mock-1");
        assert_eq!(engine.session_model().unwrap().provider, "battery-a");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, EngineEvent::ModelChange(_))),
            "routed image failover must not mutate the session model"
        );
        let agent = engine
            .built_handles()
            .expect("session built by routed turn")
            .turn_agent
            .clone();
        assert!(agent.model_override().is_none());
        let restored_target = engine
            .provider_target
            .read()
            .expect("provider target lock")
            .clone()
            .expect("provider target restored");
        assert_eq!(
            (
                restored_target.model.provider.as_str(),
                restored_target.model.id.as_str()
            ),
            ("battery-a", "mock-1")
        );

        battery_a.unregister();
        battery_b.unregister();
    }
}
