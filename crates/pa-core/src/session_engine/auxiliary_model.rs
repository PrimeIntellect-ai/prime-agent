use std::path::PathBuf;

use pa_types::ai::Model;

#[derive(Debug, Clone)]
pub struct AuxiliaryModelContext {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
}

pub(crate) fn session_fallback_with_headers(
    context: &AuxiliaryModelContext,
    session_model: &Model,
    session_api_key: Option<String>,
) -> ResolvedAuxiliaryModel {
    let auth = crate::auth::AuthStorage::create(&context.agent_dir);
    let mut registry =
        crate::models::ModelRegistry::create(auth, context.agent_dir.join("models.json"));
    let resolved = registry.get_api_key_and_headers(session_model, session_model.headers.as_ref());
    ResolvedAuxiliaryModel {
        model: session_model.clone(),
        api_key: session_api_key,
        headers: resolved.headers,
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedAuxiliaryModel {
    pub model: Model,
    pub api_key: Option<String>,
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}

fn warn_fallback(selector: &str, purpose: &str) {
    eprintln!(
        "Warning: auxiliaryModel \"{selector}\" unusable for {purpose}; using the session model."
    );
}

#[must_use]
pub fn resolve_auxiliary_model(
    context: &AuxiliaryModelContext,
    purpose: &str,
    session_model: &Model,
    session_api_key: Option<&str>,
    required_context_tokens: Option<u64>,
) -> ResolvedAuxiliaryModel {
    let fallback = || {
        session_fallback_with_headers(context, session_model, session_api_key.map(str::to_string))
    };
    let settings = crate::settings::SettingsManager::create(&context.cwd, &context.agent_dir);
    let selector = settings
        .get_auxiliary_model()
        .map(|selector| selector.trim().to_lowercase())
        .filter(|selector| !selector.is_empty());
    let Some(selector) = selector else {
        return fallback();
    };
    if format!("{}/{}", session_model.provider, session_model.id).to_lowercase() == selector {
        return fallback();
    }
    if let Some(allowlist) = settings.get_allowed_models() {
        if !crate::models::model_allowed(&selector, &allowlist) {
            warn_fallback(&selector, purpose);
            return fallback();
        }
    }
    let auth = crate::auth::AuthStorage::create(&context.agent_dir);
    let mut registry =
        crate::models::ModelRegistry::create(auth, context.agent_dir.join("models.json"));
    let model = registry
        .get_rlm_searchable_models()
        .into_iter()
        .find(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == selector)
        .cloned();
    let Some(model) = model else {
        warn_fallback(&selector, purpose);
        return fallback();
    };
    let resolved = registry.get_api_key_and_headers(&model, model.headers.as_ref());
    if !resolved.ok {
        warn_fallback(&selector, purpose);
        return fallback();
    }
    if let Some(required) = required_context_tokens {
        if model.context_window > 0 && model.context_window < required {
            warn_fallback(&selector, purpose);
            return fallback();
        }
    }
    ResolvedAuxiliaryModel {
        model,
        api_key: resolved.api_key,
        headers: resolved.headers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, provider: &str, context_window: u64) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "api": "openai-completions", "provider": provider,
            "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": context_window, "maxTokens": 100
        }))
        .unwrap()
    }

    const MODELS_JSON: &str = r#"{
      "providers": {
        "testaux": {
          "baseUrl": "http://localhost:9",
          "apiKey": "aux-key",
          "api": "openai-completions",
          "models": [ { "id": "aux-model", "name": "Aux Model", "contextWindow": 128000 } ]
        }
      }
    }"#;

    fn context_with_settings(
        settings: &serde_json::Value,
    ) -> (tempfile::TempDir, AuxiliaryModelContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.path().join("models.json"), MODELS_JSON).unwrap();
        let context = AuxiliaryModelContext {
            cwd: dir.path().to_path_buf(),
            agent_dir: dir.path().to_path_buf(),
        };
        (dir, context)
    }

    #[test]
    fn the_session_fallback_keeps_the_merged_headers() {
        let (dir, context) = context_with_settings(&serde_json::json!({}));
        std::fs::write(
            dir.path().join("auth.json"),
            serde_json::json!({
                "prime-inference": {
                    "type": "api_key",
                    "key": "test-key",
                    "primeTeam": { "teamId": "team-1", "name": "Test Team" }
                }
            })
            .to_string(),
        )
        .unwrap();
        let session = model("session-model", "prime-inference", 8_000);
        let routed = session_fallback_with_headers(&context, &session, Some("override".into()));
        assert_eq!(routed.model.id, "session-model");
        assert_eq!(routed.api_key.as_deref(), Some("override"));
        let headers = routed.headers.expect("the fallback keeps merged headers");
        assert_eq!(
            headers.get("X-Prime-Team-ID").map(String::as_str),
            Some("team-1"),
            "the stored team ships on the fallback summarizer call"
        );
    }

    #[test]
    fn unset_selector_keeps_the_session_model() {
        let (_dir, context) = context_with_settings(&serde_json::json!({}));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            None,
        );
        assert_eq!(routed.model.id, "session-model");
        assert_eq!(routed.api_key.as_deref(), Some("session-key"));
    }

    #[test]
    fn selector_equal_to_the_session_model_keeps_the_session_model() {
        let (_dir, context) =
            context_with_settings(&serde_json::json!({ "auxiliaryModel": "faux/session-model" }));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            None,
        );
        assert_eq!(routed.model.id, "session-model");
        assert_eq!(routed.api_key.as_deref(), Some("session-key"));
    }

    #[test]
    fn configured_selector_routes_to_the_auxiliary_model() {
        let (_dir, context) =
            context_with_settings(&serde_json::json!({ "auxiliaryModel": "testaux/aux-model" }));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            None,
        );
        assert_eq!(routed.model.id, "aux-model");
        assert_eq!(routed.api_key.as_deref(), Some("aux-key"));
        assert_eq!(routed.headers, None);
    }

    #[test]
    fn unknown_selector_falls_back_to_the_session_model() {
        let (_dir, context) =
            context_with_settings(&serde_json::json!({ "auxiliaryModel": "testaux/missing" }));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "branch summary",
            &session,
            Some("session-key"),
            None,
        );
        assert_eq!(routed.model.id, "session-model");
        assert_eq!(routed.api_key.as_deref(), Some("session-key"));
    }

    #[test]
    fn too_small_window_falls_back_to_the_session_model() {
        let (_dir, context) =
            context_with_settings(&serde_json::json!({ "auxiliaryModel": "testaux/aux-model" }));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            Some(200_000),
        );
        assert_eq!(routed.model.id, "session-model");
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            Some(1_000),
        );
        assert_eq!(routed.model.id, "aux-model");
    }

    #[test]
    fn selector_outside_the_allowlist_falls_back() {
        let (_dir, context) = context_with_settings(&serde_json::json!({
            "auxiliaryModel": "testaux/aux-model",
            "allowedModels": ["faux/session-model"],
        }));
        let session = model("session-model", "faux", 8_000);
        let routed = resolve_auxiliary_model(
            &context,
            "compaction summary",
            &session,
            Some("session-key"),
            None,
        );
        assert_eq!(routed.model.id, "session-model");
        assert_eq!(routed.api_key.as_deref(), Some("session-key"));
    }
}
