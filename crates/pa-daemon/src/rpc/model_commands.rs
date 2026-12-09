use std::sync::Arc;

use serde_json::{json, Value};

use pa_core::session_engine::provider_adapter::{json_round_trip, ProviderTarget};
use pa_types::ai::{Model, ModelThinkingLevel};

use super::commands::RpcState;
use super::protocol::ResponseData;

fn registry(state: &RpcState) -> pa_core::models::ModelRegistry {
    let auth = pa_core::auth::AuthStorage::create(&state.agent_dir);
    pa_core::models::ModelRegistry::create(auth, state.agent_dir.join("models.json"))
}

pub(crate) async fn set_model(
    state: &Arc<RpcState>,
    payload: &Value,
) -> Result<ResponseData, String> {
    let _ops = state.model_ops.lock().await;
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| "set_model requires a provider".to_string())?;
    let model_id = payload
        .get("modelId")
        .and_then(Value::as_str)
        .ok_or_else(|| "set_model requires a modelId".to_string())?;
    let mut registry = registry(state);
    let model = registry
        .get_available()
        .into_iter()
        .find(|candidate| candidate.provider == provider && candidate.id == model_id)
        .cloned()
        .ok_or_else(|| format!("Model not found: {provider}/{model_id}"))?;
    apply_model_selection(state, &mut registry, &model).await?;
    Ok(ResponseData::Present(
        serde_json::to_value(&model).unwrap_or(Value::Null),
    ))
}

async fn apply_model_selection(
    state: &Arc<RpcState>,
    registry: &mut pa_core::models::ModelRegistry,
    model: &Model,
) -> Result<(), String> {
    let resolved = registry.get_api_key_and_headers(model, model.headers.as_ref());
    if !resolved.ok {
        return Err(resolved
            .error
            .unwrap_or_else(|| "Model is not available: no credentials resolved".to_string()));
    }
    {
        let mut handle = state.session.handle_mut().await;
        let provider_target = ProviderTarget {
            api_key: resolved.api_key.clone(),
            model: model.clone(),
            service_tier: None,
            headers: resolved.headers.clone(),
        };
        *handle
            .provider_target
            .write()
            .map_err(|error| error.to_string())? = Some(provider_target);
        let agent = handle.engine.session.agent();
        let agent_model: pa_agent::types::Model =
            json_round_trip(model).ok_or_else(|| "model conversion failed".to_string())?;
        agent.set_model(agent_model).await;
        let current = agent.state().await.thinking_level;
        let requested = pa_core::session_engine::provider_adapter::model_thinking_level(current);
        let clamped = pa_ai::models::clamp_thinking_level(model, requested);
        agent
            .set_thinking_level(
                pa_core::session_engine::provider_adapter::map_thinking_level(clamped),
            )
            .await;
        handle.model.clone_from(model);
        handle.api_key.clone_from(&resolved.api_key);
        // The turn-boundary model facts and the system prompt follow the
        // switch: `model.info`, the usage estimate's context window, and
        // the next run's prompt describe the model NOW running.
        handle.engine.update_model_facts(model).await;
        let persistence = handle.engine.session.shared_persistence();
        let mut manager = persistence.lock().await;
        let _ = manager.append_model_change(&model.provider, &model.id);
    }
    let mut settings =
        pa_core::settings::SettingsManager::create(&state.settings_cwd().await, &state.agent_dir);
    settings
        .set_default_model_and_provider(&model.provider, &model.id)
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) async fn cycle_model(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let _ops = state.model_ops.lock().await;
    let mut registry = registry(state);
    let available: Vec<Model> = registry.get_available().into_iter().cloned().collect();
    if available.len() <= 1 {
        return Ok(ResponseData::Present(Value::Null));
    }
    let current = state.session.handle().await;
    let current_provider = current.model.provider.clone();
    let current_id = current.model.id.clone();
    drop(current);
    let index = match available
        .iter()
        .position(|model| model.provider == current_provider && model.id == current_id)
    {
        Some(index) => (index + 1) % available.len(),
        None => 0,
    };
    let next = available[index].clone();
    apply_model_selection(state, &mut registry, &next).await?;
    let level = {
        let handle = state.session.handle().await;
        let agent = handle.engine.session.agent();
        serde_json::to_value(agent.state().await.thinking_level).unwrap_or(json!("off"))
    };
    Ok(ResponseData::Present(json!({
        "model": next,
        "thinkingLevel": level,
    })))
}

pub(crate) async fn get_available_models(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let mut registry = registry(state);
    let models = registry.refresh_available_models().await;
    Ok(ResponseData::Present(json!({ "models": models })))
}

const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub(crate) async fn set_thinking_level(
    state: &Arc<RpcState>,
    payload: &Value,
) -> Result<ResponseData, String> {
    let _ops = state.model_ops.lock().await;
    let level = payload
        .get("level")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid thinking level: expected a string".to_string())?;
    let Some(parsed) = pa_ai::models::thinking_level_from_str(level) else {
        return Err(format!(
            "Invalid thinking level \"{level}\". Valid values: {}",
            THINKING_LEVELS.join(", ")
        ));
    };
    apply_thinking_level(state, parsed).await?;
    Ok(ResponseData::Absent)
}

async fn apply_thinking_level(
    state: &Arc<RpcState>,
    level: ModelThinkingLevel,
) -> Result<(), String> {
    let (wire_level, changed) = {
        let handle = state.session.handle_mut().await;
        let agent = handle.engine.session.agent();
        let model = handle.model.clone();
        let clamped = pa_ai::models::clamp_thinking_level(&model, level);
        let previous =
            serde_json::to_value(agent.state().await.thinking_level).unwrap_or(json!("off"));
        agent
            .set_thinking_level(
                pa_core::session_engine::provider_adapter::map_thinking_level(clamped),
            )
            .await;
        let wire_level =
            serde_json::to_value(agent.state().await.thinking_level).unwrap_or(json!("off"));
        let changed = wire_level != previous;
        if changed {
            let persistence = handle.engine.session.shared_persistence();
            let mut manager = persistence.lock().await;
            if let Err(error) =
                manager.append_thinking_level_change(wire_level.as_str().unwrap_or("off"))
            {
                eprintln!("pa-daemon: thinking level row not persisted: {error}");
            }
            if model.reasoning || clamped != ModelThinkingLevel::Off {
                let mut settings =
                    pa_core::settings::SettingsManager::create(manager.get_cwd(), &state.agent_dir);
                settings
                    .set_default_thinking_level(
                        pa_core::settings::ThinkingLevelSetting::from_model_level(clamped),
                    )
                    .map_err(|error| error.to_string())?;
            }
        }
        (wire_level, changed)
    };
    if changed {
        state
            .session
            .write_connection_output(json!({
                "type": "thinking_level_changed",
                "level": wire_level,
            }))
            .await;
    }
    Ok(())
}

pub(crate) async fn cycle_thinking_level(state: &Arc<RpcState>) -> Result<ResponseData, String> {
    let _ops = state.model_ops.lock().await;
    let handle = state.session.handle().await;
    let model = handle.model.clone();
    let agent = handle.engine.session.agent();
    if !model.reasoning {
        return Ok(ResponseData::Present(Value::Null));
    }
    let levels = pa_ai::models::get_supported_thinking_levels(&model);
    if levels.is_empty() {
        return Ok(ResponseData::Present(Value::Null));
    }
    let current = pa_core::session_engine::provider_adapter::model_thinking_level(
        agent.state().await.thinking_level,
    );
    drop(handle);
    let next = match levels.iter().position(|level| *level == current) {
        Some(index) => levels[(index + 1) % levels.len()],
        None => levels[0],
    };
    apply_thinking_level(state, next).await?;
    Ok(ResponseData::Present(json!({ "level": next.wire_name() })))
}

pub(crate) async fn set_queue_mode(
    state: &Arc<RpcState>,
    payload: &Value,
    name: &str,
) -> Result<ResponseData, String> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} requires a mode"))?;
    let mode = match mode {
        "all" => pa_agent::agent::QueueMode::All,
        "one-at-a-time" => pa_agent::agent::QueueMode::OneAtATime,
        other => {
            return Err(format!(
                "Invalid queue mode \"{other}\". Valid values: all, one-at-a-time"
            ));
        }
    };
    let handle = state.session.handle().await;
    let agent = handle.engine.session.agent();
    if name == "set_steering_mode" {
        agent.set_steering_mode(mode);
    } else {
        agent.set_follow_up_mode(mode);
    }
    drop(handle);
    let mut settings =
        pa_core::settings::SettingsManager::create(&state.settings_cwd().await, &state.agent_dir);
    let setting = match mode {
        pa_agent::agent::QueueMode::All => pa_core::settings::QueueModeSetting::All,
        pa_agent::agent::QueueMode::OneAtATime => pa_core::settings::QueueModeSetting::OneAtATime,
    };
    if name == "set_steering_mode" {
        settings
            .set_steering_mode(setting)
            .map_err(|error| error.to_string())?;
    } else {
        settings
            .set_follow_up_mode(setting)
            .map_err(|error| error.to_string())?;
    }
    Ok(ResponseData::Absent)
}
