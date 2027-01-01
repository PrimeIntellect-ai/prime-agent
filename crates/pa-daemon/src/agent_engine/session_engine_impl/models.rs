use super::{json, Value};

macro_rules! models {
    () => {
        fn model_context_window(&self) -> Option<u64> {
            self.resolve_model().ok().map(|model| model.context_window)
        }

        fn creation_model(&self) -> Option<(String, String)> {
            let model = self.resolve_registry_model().ok()?;
            Some((model.provider.clone(), model.id))
        }

        /// Restore through the bounded readiness wait. An explicit create flag
        /// wins; a failed restore is never silent
        /// ([`Self::model_fallback_message`]).
        fn restore_session_model(
            &self,
            session_path: &std::path::Path,
            saved: Option<crate::engine::SavedSessionContext>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let path = session_path.to_path_buf();
            Box::pin(async move {
                self.restore_session_model_at(&path, saved).await;
            })
        }

        /// The non-silent record of a revived session's model falling back.
        fn model_fallback_message(&self) -> Option<String> {
            // An explicit model selection (a /model switch or a create flag)
            // supersedes the startup fallback: the user has moved on.
            if self.current_selection().model.is_some() {
                return None;
            }
            let decision = self
                .restored_model
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()?;
            let current = self
                .session_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .unwrap_or_default();
            if decision.session_file != current {
                return None;
            }
            decision.fallback_message
        }

        fn configure_service_tier(&self, tier: Option<pa_types::ai::ServiceTier>) {
            *self.service_tier.write().expect("service tier lock") = tier;
            if let Some(target) = self
                .provider_target
                .write()
                .expect("provider target lock")
                .as_mut()
            {
                target.service_tier = tier;
            }
        }

        fn configure_transport(&self, transport: pa_core::settings::TransportSetting) {
            *self.transport.write().expect("transport lock") = transport;
        }

        fn configure_model(&self, selection: EngineModelSelection) {
            // Merge like the TS runtime config: explicit wire flags replace; absent fields keep.
            let replaces_key = selection.api_key.is_some();
            {
                let mut current = self.selection.write().expect("model selection lock");
                if selection.provider.is_some() {
                    current.provider = selection.provider;
                }
                if selection.model.is_some() {
                    current.model = selection.model;
                }
                if selection.api_key.is_some() {
                    current.api_key = selection.api_key;
                }
                if selection.thinking.is_some() {
                    current.thinking = selection.thinking;
                }
            }
            if replaces_key {
                self.bind_selection_api_key();
            }
            // The merge may have changed the selection: drop the cached level;
            // later summary/state calls stay side-effect-free.
            *self
                .effective_thinking
                .write()
                .expect("effective thinking lock") = None;
            let _ = self.effective_thinking();
        }

        fn configure_create_model(&self, selection: EngineModelSelection) {
            // The create's explicit flags fold into the runtime config (TS
            // `mergeAgentSessionRuntimeConfig`) and must survive the restore reset.
            {
                let mut initial = self
                    .initial_selection
                    .write()
                    .expect("initial selection lock");
                if selection.provider.is_some() {
                    initial.provider.clone_from(&selection.provider);
                }
                if selection.model.is_some() {
                    initial.model.clone_from(&selection.model);
                }
                if selection.api_key.is_some() {
                    initial.api_key.clone_from(&selection.api_key);
                }
                if selection.thinking.is_some() {
                    initial.thinking = selection.thinking;
                }
            }
            self.configure_model(selection);
        }

        fn switch_model(&self, selection: EngineModelSelection) -> bool {
            if let (Some(provider), Some(model)) =
                (selection.provider.as_deref(), selection.model.as_deref())
            {
                let selector = format!("{provider}/{model}");
                let allowlist = crate::model_allowlist::load(&self.cwd(), &self.config.agent_dir);
                if crate::model_allowlist::assert_allowed(&allowlist, &selector).is_err() {
                    return false;
                }
            }
            self.rebuild_request_auth_registry();
            let model = {
                // Serialize the generation bump and every session-model write
                // (`selection`, `provider_target`, live agent model/thinking,
                // in-memory persistence, and turn-boundary model facts) under
                // `reload_lock` with the failover callbacks and image-route
                // swaps, so a concurrent failover switch or restore can never
                // overtake or overwrite the user's selected model.
                let _reload_serialized = self.reload_lock.blocking_lock();
                self.configure_model(selection);
                let Ok(model) = self.resolve_model() else {
                    return false;
                };
                self.model_switch_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // When an image-model route is armed for an in-flight batch, keep
                // the routed serving target active for this turn; `clear_image_route`
                // installs the new session model as soon as the episode settles.
                let image_route_armed = self
                    .image_route
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some();
                if !image_route_armed {
                    let mut target = self.provider_target.write().expect("provider target lock");
                    // The daemon's stream re-resolves request auth per provider
                    // call; the slot's auth half is write-only here.
                    *target = Some(ProviderTarget {
                        service_tier: *self.service_tier.read().expect("service tier lock"),
                        api_key: None,
                        model: model.clone(),
                        headers: None,
                    });
                }
                let core = self.session.blocking_lock().clone();
                if let Some(core) = core {
                    let provider = model.provider.clone();
                    let model_id = model.id.clone();
                    // ONE agent-lock acquisition updates model and level together
                    // (a mid-switch turn never sees a mismatch). No durable
                    // `thinking_level_change` row — `/thinking` owns it.
                    let level = map_thinking_level(self.effective_thinking());
                    self.runtime.block_on(async {
                        let _ = core
                            .session
                            .set_model_and_thinking_level(&model, &provider, &model_id, level)
                            .await;
                        // The turn-boundary model facts and the system prompt follow the
                        // switch. A core that is not built yet builds for the new model.
                        core.update_model_facts(&model).await;
                    });
                }
                model
            };
            if let Some(children) = &self.children {
                children.set_model(format!("{}/{}", model.provider, model.id));
            }
            true
        }

        fn supported_thinking_levels(&self) -> Option<Vec<String>> {
            self.resolve_model().ok().as_ref().map(thinking_level_names)
        }

        fn switch_thinking_level(&self, level: pa_types::ai::ModelThinkingLevel) -> bool {
            self.configure_model(EngineModelSelection {
                thinking: Some(level),
                ..Default::default()
            });
            // The effective level is the request clamped to the model's support;
            // the agent follows next turn.
            let effective = self.effective_thinking();
            let session = self.session.blocking_lock();
            if let Some(core) = session.as_deref() {
                let _ = self.runtime.block_on(
                    core.session
                        .set_thinking_level(map_thinking_level(effective)),
                );
            }
            true
        }

        fn effective_thinking_level(&self) -> Option<String> {
            Some(self.effective_thinking().wire_name().to_string())
        }

        fn switch_subagent_effort(&self, effort: pa_types::ai::SubagentEffort) -> bool {
            self.runtime
                .block_on(self.switch_subagent_effort_async(effort))
        }

        fn effective_subagent_effort(&self) -> Option<pa_types::ai::SubagentEffort> {
            *self.subagent_effort.read().expect("subagent effort lock")
        }

        fn configure_startup(&self, is_continuing: bool) {
            self.startup_is_continuing
                .store(is_continuing, std::sync::atomic::Ordering::Relaxed);
            // The create's model selection is complete (the saved-model restore):
            // bind an explicit key to the model it selected.
            if self.current_selection().api_key.is_some() {
                self.bind_selection_api_key();
            }
        }

        fn model_identity(&self) -> (Option<String>, Option<String>) {
            let selection = self.current_selection();
            (selection.provider, selection.model)
        }

        fn model_metadata(&self) -> Option<Value> {
            self.resolve_model().ok().as_ref().map(model_metadata_value)
        }

        fn model_details(
            &self,
            thinking_levels: bool,
        ) -> (Option<Value>, Option<u64>, Option<Vec<String>>) {
            let Ok(model) = self.resolve_model() else {
                return (None, None, None);
            };
            (
                Some(model_metadata_value(&model)),
                Some(model.context_window),
                thinking_levels.then(|| thinking_level_names(&model)),
            )
        }

        fn is_quota_parked(&self) -> bool {
            AgentSessionEngine::is_quota_parked(self)
        }
    };
}

pub(super) use models;

/// The connection-state wire data of a resolved model (`{ id, provider, reasoning }`, ...).
pub(super) fn model_metadata_value(model: &pa_types::ai::Model) -> Value {
    json!({
        "id": model.id,
        "name": model.name,
        "api": model.api,
        "provider": model.provider,
        "reasoning": model.reasoning,
    })
}

/// A resolved model's supported thinking levels as wire names.
pub(super) fn thinking_level_names(model: &pa_types::ai::Model) -> Vec<String> {
    pa_ai::models::get_supported_thinking_levels(model)
        .into_iter()
        .map(|level| level.wire_name().to_string())
        .collect()
}
