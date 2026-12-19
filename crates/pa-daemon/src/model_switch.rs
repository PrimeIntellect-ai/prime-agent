//! The live model/thinking switches (`set_model`, `set_thinking_level`).
//! The engine owns the runtime switch; this module owns the wire
//! contract: registry resolution, the durable `model_change` /
//! `thinking_level_change` rows, and the persisted settings defaults.

use serde_json::Value;

use crate::engine::EngineModelSelection;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::Worker;

/// The wire levels a thinking switch accepts (TS `ThinkingLevel`).
const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

impl Worker {
    /// `set_model { provider, modelId }`: resolve through the registry's
    /// available catalog, enforce the daemon model allowlist (outside it
    /// fails loudly, never a fallback), switch the engine, record the
    /// durable `model_change` row, and persist the settings default. The
    /// switch parks the runtime, so it runs on the blocking pool.
    pub(crate) async fn handle_set_model(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_model") {
            return response;
        }
        // Worker commands dispatch concurrently: a model switch runs under
        // the replacement gate so a session swap's model restore can never
        // interleave with it (one session, one mutation at a time).
        let _replacement_gate = self.replacement_gate.lock().await;
        let Some(provider) = payload.get("provider").and_then(Value::as_str) else {
            return response_failure(None, "set_model", "set_model requires a provider", None);
        };
        let Some(model_id) = payload.get("modelId").and_then(Value::as_str) else {
            return response_failure(None, "set_model", "set_model requires a modelId", None);
        };
        let model = match resolve_available_model(&self.config.agent_dir, provider, model_id) {
            Ok(model) => model,
            // A model whose provider is not signed in is a typed refusal
            // (`errorInfo.modelProviderUnauthenticated`): the client offers
            // the sign-in flow and retries.
            Err(
                refusal @ pa_core::models::SetModelSelectionError::ProviderUnauthenticated {
                    ..
                },
            ) => {
                return response_failure(
                    None,
                    "set_model",
                    &refusal.to_string(),
                    Some(
                        pa_types::daemon::DaemonErrorInfo::ModelProviderUnauthenticated {
                            provider: refusal
                                .unauthenticated_provider()
                                .expect("the sign-in refusal names its provider")
                                .to_string(),
                        },
                    ),
                );
            }
            Err(error) => return response_failure(None, "set_model", &error.to_string(), None),
        };
        // The daemon model allowlist (settings `allowedModels`): outside
        // it fails loudly, never a fallback.
        let selector = format!("{provider}/{model_id}");
        let cwd = {
            let core = self.core.lock().unwrap();
            core.cwd.clone()
        };
        let allowlist =
            crate::model_allowlist::load(std::path::Path::new(&cwd), &self.config.agent_dir);
        if let Err(refusal) = crate::model_allowlist::assert_allowed(&allowlist, &selector) {
            // The event rides the typed refusal only (the other seams'
            // rule): a fail-closed unreadable-allowlist error is a
            // settings problem, not an allowlist refusal.
            if refusal
                .downcast_ref::<pa_core::models::ModelAllowlistRefusal>()
                .is_some()
            {
                if let Some(agent_engine) = &self.agent_engine {
                    agent_engine.note_model_refused("set_model", &selector);
                }
            }
            return response_failure(None, "set_model", &refusal.to_string(), None);
        }
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let provider = provider.to_string();
        let model_id = model_id.to_string();
        let switched = tokio::task::spawn_blocking(move || {
            if !engine.switch_model(EngineModelSelection {
                provider: Some(provider.clone()),
                model: Some(model_id.clone()),
                api_key: None,
                thinking: None,
            }) {
                return None;
            }
            let cwd = {
                let mut core = core.lock().unwrap();
                if let Some(store) = core.store.as_mut() {
                    // TS `appendModelChange` records every switch, even to
                    // the current model.
                    let _ = store.persist_entry(
                        "model_change",
                        serde_json::json!({ "provider": provider, "modelId": model_id }),
                    );
                }
                core.cwd.clone()
            };
            // TS `session.setModel` persists the default provider/model so
            // the next session starts on the switched model.
            let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
            let _ = settings.set_default_model_and_provider(&provider, &model_id);
            Some(())
        })
        .await
        .unwrap_or(None);
        if switched.is_none() {
            return response_failure(
                None,
                "set_model",
                "This session does not support model switching",
                None,
            );
        }
        // TS `session.setModel` re-clamps the tier for the switched model:
        // an unsupported preference degrades to `default`.
        self.clamp_service_tier_for_model();
        // The switched model reaches the roster surfaces immediately (TS
        // schedules a roster flush after the switch).
        self.push_roster_delta();
        response_success(
            None,
            "set_model",
            Some(serde_json::to_value(&model).unwrap_or(Value::Null)),
        )
    }

    /// `set_thinking_level { level }`: apply the requested level through
    /// the engine (clamped to the model's supported levels) and record the
    /// durable `thinking_level_change` row only when the effective level
    /// changed; the settings default follows.
    pub(crate) async fn handle_set_thinking_level(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_thinking_level") {
            return response;
        }
        let Some(level) = payload.get("level").and_then(Value::as_str) else {
            return response_failure(
                None,
                "set_thinking_level",
                "Invalid thinking level: expected a string",
                None,
            );
        };
        let Some(parsed) = pa_ai::models::thinking_level_from_str(level) else {
            return response_failure(
                None,
                "set_thinking_level",
                &format!(
                    "Invalid thinking level \"{level}\". Valid values: {}",
                    THINKING_LEVELS.join(", ")
                ),
                None,
            );
        };
        let previous = self.engine.effective_thinking_level();
        // The blocking switch owns the pre-switch level (the durable-row
        // change gate); the handler keeps its own copy for the roster push.
        let previous_level = previous.clone();
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let reasoning = self
            .engine
            .model_metadata()
            .and_then(|model| model.get("reasoning").and_then(Value::as_bool))
            .unwrap_or(false);
        let applied = tokio::task::spawn_blocking(move || {
            if !engine.switch_thinking_level(parsed) {
                return None;
            }
            let effective = engine
                .effective_thinking_level()
                .unwrap_or_else(|| "off".to_string());
            // TS records the durable row only when the effective level
            // changed.
            if previous.as_deref() == Some(effective.as_str()) {
                return Some(effective);
            }
            let cwd = {
                let mut core = core.lock().unwrap();
                if let Some(store) = core.store.as_mut() {
                    let _ = store.persist_entry(
                        "thinking_level_change",
                        serde_json::json!({ "thinkingLevel": effective }),
                    );
                }
                core.cwd.clone()
            };
            // TS persists the default when the model can think or the level
            // is a real reasoning request; the persisted value is the
            // clamped effective level, not the raw request.
            if reasoning || effective != "off" {
                let effective_level = pa_ai::models::thinking_level_from_str(&effective)
                    .expect("the engine reports a valid wire level");
                let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
                let _ = settings.set_default_thinking_level(
                    pa_core::settings::ThinkingLevelSetting::from_model_level(effective_level),
                );
            }
            Some(effective)
        })
        .await
        .unwrap_or(None);
        if applied.is_none() {
            return response_failure(
                None,
                "set_thinking_level",
                "This session does not support thinking levels",
                None,
            );
        }
        // The changed level reaches the roster surfaces immediately (TS
        // emits `thinking_level_changed`, a roster-flush trigger).
        if applied.as_deref() != previous_level.as_deref() {
            self.push_roster_delta();
        }
        response_success(None, "set_thinking_level", None)
    }

    pub(crate) async fn handle_set_subagent_effort(&self, payload: &Value) -> DaemonResponse {
        if let Err(response) = self.require_created("set_subagent_effort") {
            return response;
        }
        let _replacement_gate = self.replacement_gate.lock().await;
        let Some(level) = payload.get("level").and_then(Value::as_str) else {
            return response_failure(
                None,
                "set_subagent_effort",
                "Invalid subagent effort: expected a string",
                None,
            );
        };
        let Some(parsed) = pa_types::ai::subagent_effort_from_str(level) else {
            return response_failure(
                None,
                "set_subagent_effort",
                &format!(
                    "Invalid subagent effort \"{level}\". Valid values: {}",
                    pa_types::ai::SUBAGENT_EFFORT_LEVELS.join(", ")
                ),
                None,
            );
        };
        let previous = self
            .engine
            .effective_subagent_effort()
            .or_else(|| self.core.lock().unwrap().subagent_effort);
        let engine = std::sync::Arc::clone(&self.engine);
        let core = std::sync::Arc::clone(&self.core);
        let agent_dir = self.config.agent_dir.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            if !engine.switch_subagent_effort(parsed) {
                return None;
            }
            let cwd = {
                let mut core = core.lock().unwrap();
                core.subagent_effort = Some(parsed);
                core.cwd.clone()
            };
            let mut settings = pa_core::settings::SettingsManager::create(&cwd, &agent_dir);
            let save_result = settings
                .set_default_subagent_effort(parsed)
                .map_err(|error| error.to_string());
            Some((parsed, save_result))
        })
        .await
        .ok()
        .flatten();
        let Some((applied, save_result)) = outcome else {
            return response_failure(
                None,
                "set_subagent_effort",
                "This session does not support subagent effort",
                None,
            );
        };
        if Some(applied) != previous {
            self.push_roster_delta();
        }
        if let Err(error) = save_result {
            return response_failure(
                None,
                "set_subagent_effort",
                &format!(
                    "Applied subagent effort \"{level}\" to this session, but failed to persist defaultSubagentEffort: {error}"
                ),
                None,
            );
        }
        response_success(None, "set_subagent_effort", None)
    }
}

/// Resolve one `(provider, modelId)` pair against the registry's
/// available catalog (auth-configured models): a model that exists
/// without a signed-in provider is the typed sign-in refusal.
fn resolve_available_model(
    agent_dir: &std::path::Path,
    provider: &str,
    model_id: &str,
) -> Result<pa_types::ai::Model, pa_core::models::SetModelSelectionError> {
    let auth = pa_core::auth::AuthStorage::create(agent_dir);
    pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"))
        .resolve_set_model_selection(provider, model_id)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn worker_config(dir: &std::path::Path) -> crate::worker::WorkerConfig {
        crate::worker::WorkerConfig {
            socket_path: dir.join("worker.sock"),
            supervisor_socket_path: std::path::PathBuf::new(),
            token: "token".to_string(),
            worker_instance_id: String::new(),
            active_session_id: "allowlist-session".to_string(),
            agent_dir: dir.join("agent"),
            recovery_journal_path: dir.join("recovery.jsonl"),
            telemetry_disabled: None,
            script: Some(json!({ "responses": ["ack"] })),
        }
    }

    /// A models.json fixture the `set_model` resolution reads (same shape
    /// as the setting-switches tests).
    fn models_fixture(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("agent")).expect("agent dir");
        std::fs::write(
            dir.join("agent").join("models.json"),
            json!({
                "providers": {
                    "prime-inference": {
                        "api": "openai-completions",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "apiKey": "sk-test",
                        "models": [
                            { "id": "mock-1", "name": "Mock 1", "api": "openai-completions",
                              "baseUrl": "http://127.0.0.1:9/v1", "contextWindow": 128_000,
                              "maxTokens": 4096 }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .expect("write models.json");
    }

    #[tokio::test]
    async fn set_model_refuses_models_outside_the_allowlist() {
        async fn dispatch_set_model(
            worker: &std::sync::Arc<crate::worker::Worker>,
        ) -> crate::protocol::DaemonResponse {
            worker
                .dispatch(
                    "set_model",
                    &json!({
                        "activeSessionId": "allowlist-session",
                        "provider": "prime-inference",
                        "modelId": "mock-1"
                    }),
                )
                .await
        }

        let dir = std::env::temp_dir().join(format!("pa-worker-al-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        models_fixture(&dir);
        std::fs::write(
            dir.join("agent").join("settings.json"),
            json!({ "allowedModels": ["anthropic/*"] }).to_string(),
        )
        .unwrap();
        let worker = std::sync::Arc::new(crate::worker::Worker::new(worker_config(&dir), None));
        let created = worker
            .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
            .await;
        assert!(created.success, "create failed: {created:?}");
        let response = dispatch_set_model(&worker).await;
        assert!(!response.success);
        assert_eq!(response.command, "set_model");
        assert_eq!(
            response.error.as_deref(),
            Some("Model \"prime-inference/mock-1\" is blocked by the daemon model allowlist (settings \"allowedModels\"); the daemon never falls back to a different model. Allow it in the settings or pick an allowed model.")
        );

        // An allowing allowlist opens the gate: the scripted engine then
        // fails with its own non-switching message.
        std::fs::write(
            dir.join("agent").join("settings.json"),
            json!({ "allowedModels": ["prime-inference/*"] }).to_string(),
        )
        .unwrap();
        let response = dispatch_set_model(&worker).await;
        assert!(
            !response.success,
            "the scripted harness does not switch models"
        );
        assert_eq!(
            response.error.as_deref(),
            Some("This session does not support model switching")
        );

        // No allowlist configured: the TS behavior (the gate is a no-op).
        std::fs::remove_file(dir.join("agent").join("settings.json")).unwrap();
        let response = dispatch_set_model(&worker).await;
        assert_eq!(
            response.error.as_deref(),
            Some("This session does not support model switching")
        );
    }

    #[tokio::test]
    async fn set_model_refuses_an_unsigned_in_provider_with_the_typed_sign_in_error() {
        let dir = std::env::temp_dir().join(format!("pa-worker-si-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        models_fixture(&dir);
        let worker = std::sync::Arc::new(crate::worker::Worker::new(worker_config(&dir), None));
        let created = worker
            .dispatch("create", &json!({ "noSession": true, "cwd": dir }))
            .await;
        assert!(created.success, "create failed: {created:?}");

        let (provider, model_id) = first_built_in_anthropic_model();
        let response = worker
            .dispatch(
                "set_model",
                &json!({
                    "activeSessionId": "allowlist-session",
                    "provider": provider,
                    "modelId": model_id,
                }),
            )
            .await;
        assert!(!response.success, "the unsigned provider refuses");
        assert_eq!(response.command, "set_model");
        assert_eq!(
            response.error.as_deref(),
            Some(
                "Provider \"anthropic\" is not signed in. Sign in to the provider (the TUI's /login command), then set the model again."
            )
        );
        assert_eq!(
            response.error_info,
            Some(
                pa_types::daemon::DaemonErrorInfo::ModelProviderUnauthenticated {
                    provider: "anthropic".to_string(),
                }
            )
        );

        let response = worker
            .dispatch(
                "set_model",
                &json!({
                    "activeSessionId": "allowlist-session",
                    "provider": "anthropic",
                    "modelId": "no-such-model",
                }),
            )
            .await;
        assert!(!response.success);
        assert_eq!(
            response.error.as_deref(),
            Some("Model not found: anthropic/no-such-model")
        );
        assert_eq!(response.error_info, None);
    }

    #[test]
    fn thinking_levels_wire_names_match_the_enum() {
        // Every wire name must parse; the list is the exact TS
        // `ThinkingLevel` vocabulary.
        for level in THINKING_LEVELS {
            assert!(
                pa_ai::models::thinking_level_from_str(level).is_some(),
                "{level} must parse"
            );
        }
        assert!(pa_ai::models::thinking_level_from_str("sideways").is_none());
    }

    #[test]
    fn resolution_classifies_the_sign_in_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        models_fixture(dir.path());
        let agent_dir = dir.path().join("agent");
        // The signed-in provider keeps resolving (the regression guard).
        let model = resolve_available_model(&agent_dir, "prime-inference", "mock-1")
            .expect("the signed-in provider resolves");
        assert_eq!(model.id, "mock-1");

        let (provider, model_id) = first_built_in_anthropic_model();
        let error = resolve_available_model(&agent_dir, &provider, &model_id)
            .expect_err("an unsigned provider refuses with the sign-in class");
        assert_eq!(
            error,
            pa_core::models::SetModelSelectionError::ProviderUnauthenticated {
                provider: provider.clone()
            }
        );
        assert_eq!(error.unauthenticated_provider(), Some(provider.as_str()));
        assert_eq!(
            error.to_string(),
            "Provider \"anthropic\" is not signed in. Sign in to the provider (the TUI's /login command), then set the model again."
        );

        let error = resolve_available_model(&agent_dir, &provider, "no-such-model")
            .expect_err("an unknown model fails with the TS message");
        assert_eq!(
            error,
            pa_core::models::SetModelSelectionError::NotFound {
                provider: provider.clone(),
                model_id: "no-such-model".to_string(),
            }
        );
        assert_eq!(
            error.to_string(),
            format!("Model not found: {provider}/no-such-model")
        );
    }

    #[test]
    fn an_unauthorized_private_model_keeps_the_ts_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        models_fixture(dir.path());
        let agent_dir = dir.path().join("agent");
        // The fixture signs the provider in but grants no private-model
        // authorization (no Prime credential, no explicit ids).
        let error = resolve_available_model(&agent_dir, "prime-inference", "internal/glm-5.2-fast")
            .expect_err("the unauthorized private model refuses");
        assert_eq!(
            error,
            pa_core::models::SetModelSelectionError::NotFound {
                provider: "prime-inference".to_string(),
                model_id: "internal/glm-5.2-fast".to_string(),
            }
        );
    }

    /// A stale-auth provider keeps the switch (the TS daemon's
    /// full-catalog fallback; the lookup never mutates stale state).
    #[test]
    fn stale_auth_keeps_the_set_model_switch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let mut auth = pa_core::auth::AuthStorage::create(&agent_dir);
        auth.set(
            "anthropic",
            pa_core::auth::AuthCredential::ApiKey {
                key: "sk-stale".to_string(),
                prime_team: None,
            },
        );
        assert!(
            auth.mark_auth_stale("anthropic"),
            "the stored credential marks stale"
        );
        let registry = pa_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"));
        let (provider, model_id) = first_built_in_anthropic_model();
        let model = registry
            .resolve_set_model_selection(&provider, &model_id)
            .expect("a stale-auth provider keeps the switch");
        assert_eq!(model.id, model_id);
    }

    /// The first built-in Anthropic catalog model (a fixture-free
    /// unauthenticated provider).
    fn first_built_in_anthropic_model() -> (String, String) {
        let model = pa_ai::models_generated::get_models("anthropic")
            .first()
            .copied()
            .expect("the generated catalog has anthropic models");
        (model.provider.clone(), model.id.clone())
    }

    #[test]
    fn resolution_errors_carry_the_ts_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("models.json"),
            serde_json::json!({
                "providers": {
                    "prime-inference": {
                        "api": "openai-completions",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "apiKey": "sk-test",
                        "models": [
                            { "id": "mock-1", "name": "Mock 1", "api": "openai-completions",
                              "baseUrl": "http://127.0.0.1:9/v1", "contextWindow": 128_000,
                              "maxTokens": 4096 }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .expect("write models.json");
        let model =
            resolve_available_model(dir.path(), "prime-inference", "mock-1").expect("resolves");
        assert_eq!(model.id, "mock-1");
        let error = resolve_available_model(dir.path(), "prime-inference", "nope")
            .expect_err("unknown model fails");
        assert_eq!(error.to_string(), "Model not found: prime-inference/nope");
    }
}
