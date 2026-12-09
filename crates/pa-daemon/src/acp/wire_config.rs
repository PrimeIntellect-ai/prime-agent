use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

use super::config_options::{
    config_options_value, model_value, publish_config_options, session_config_options, PickerModel,
    SessionConfigOption,
};
use super::daemon::{DaemonAcpState, DaemonLink};
use super::jsonrpc;
use super::producer::{self, UpdateProducer};
use super::types;
use pa_types::daemon::DaemonCommand;

pub(crate) struct HostedConfig {
    pub(crate) queue: tokio::sync::Mutex<()>,
    pub(crate) published: tokio::sync::Mutex<Vec<SessionConfigOption>>,
    pub(crate) models: tokio::sync::Mutex<Vec<pa_types::ai::Model>>,
    pub(crate) context_window: std::sync::atomic::AtomicU64,
}

pub(super) async fn handle_set_config_option(
    id: Value,
    params: Value,
    link: &Arc<DaemonLink>,
    state: &Arc<Mutex<DaemonAcpState>>,
    tx: producer::FrameSink,
) {
    let params = types::SetConfigOptionParams::parse(&params);
    let resolved = {
        let guard = state.lock().await;
        guard
            .session
            .as_ref()
            .filter(|hosted| hosted.acp_session_id == params.session_id)
            .map(|hosted| {
                (
                    hosted.daemon_active_session_id.clone(),
                    Arc::clone(&hosted.config),
                    Arc::clone(&hosted.producer),
                )
            })
    };
    let Some((daemon_session_id, config, producer)) = resolved else {
        let _ = tx.send(jsonrpc::error_response(
            &id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "reason": format!("Unknown ACP session: {}", params.session_id) })),
        ));
        return;
    };
    let _guard = config.queue.lock().await;
    let live = {
        let guard = state.lock().await;
        guard.session_close_done.is_none()
            && guard
                .session
                .as_ref()
                .is_some_and(|hosted| hosted.acp_session_id == params.session_id)
    };
    let outcome = if live {
        apply_wire_config(
            link,
            &daemon_session_id,
            &config,
            &params.config_id,
            params.value.as_str(),
        )
        .await
    } else {
        Err(WireConfigError::invalid_params(
            "ACP session is closed or closing",
        ))
    };
    if let Err(error) = outcome {
        let _ = tx.send(error.response(&id));
        return;
    }
    let options = match refresh_wire_config(link, &daemon_session_id, &config, &producer).await {
        Ok(options) => options,
        Err(error) => {
            let _ = tx.send(error.response(&id));
            return;
        }
    };
    let _ = tx.send(jsonrpc::response(&id, &config_options_value(&options)));
}

pub(super) enum WireConfigError {
    InvalidParams(String),
    Internal(String),
}

impl WireConfigError {
    fn invalid_params(reason: impl Into<String>) -> WireConfigError {
        WireConfigError::InvalidParams(reason.into())
    }

    fn internal(details: impl Into<String>) -> WireConfigError {
        WireConfigError::Internal(details.into())
    }

    fn response(self, id: &Value) -> Value {
        match self {
            WireConfigError::InvalidParams(reason) => jsonrpc::error_response(
                id,
                jsonrpc::INVALID_PARAMS,
                "Invalid params",
                Some(&json!({ "reason": reason })),
            ),
            WireConfigError::Internal(details) => jsonrpc::error_response(
                id,
                jsonrpc::INTERNAL_ERROR,
                "Internal error",
                Some(&json!({ "details": details })),
            ),
        }
    }
}

async fn apply_wire_config(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    config: &Arc<HostedConfig>,
    config_id: &str,
    value: Option<&str>,
) -> Result<(), WireConfigError> {
    match (config_id, value) {
        ("model", Some(value)) => {
            let state = fetch_connection_state(link, daemon_session_id).await;
            let current = state
                .as_ref()
                .and_then(|state| PickerModel::from_connection_state(&state["model"]));
            if current
                .as_ref()
                .map(|model| model_value(&model.provider, &model.id))
                .as_deref()
                == Some(value)
            {
                return Ok(());
            }
            let models = fetch_available_models(link, daemon_session_id)
                .await
                .map_err(|_| {
                    WireConfigError::invalid_params(
                        "Model discovery is unavailable; try again later",
                    )
                })?;
            let model = models
                .iter()
                .find(|model| model_value(&model.provider, &model.id) == value)
                .cloned()
                .ok_or_else(|| {
                    WireConfigError::invalid_params(format!("Unavailable model: {value}"))
                })?;
            let response = link
                .request(DaemonCommand::SetModel {
                    id: None,
                    active_session_id: daemon_session_id.to_string(),
                    provider: model.provider.clone(),
                    model_id: model.id.clone(),
                    rest: Map::default(),
                })
                .await
                .map_err(|error| WireConfigError::internal(error.to_string()))?;
            if !response.success {
                return Err(WireConfigError::internal(
                    response
                        .error
                        .unwrap_or_else(|| "the model switch failed".to_string()),
                ));
            }
            *config.models.lock().await = models;
            Ok(())
        }
        ("thought_level", Some(value)) => {
            let Some(state) = fetch_connection_state(link, daemon_session_id).await else {
                return Err(WireConfigError::internal(
                    "the worker's live state could not be read; try again",
                ));
            };
            let levels: Vec<String> = match state.get("availableThinkingLevels") {
                Some(levels) => serde_json::from_value(levels.clone()).map_err(|_| {
                    WireConfigError::internal(
                        "the worker's state did not answer the supported levels; try again",
                    )
                })?,
                None => {
                    return Err(WireConfigError::internal(
                        "the worker's state did not answer the supported levels; try again",
                    ))
                }
            };
            let supported = levels.iter().any(|level| level != "off")
                && levels.iter().any(|level| level == value);
            if !supported {
                return Err(WireConfigError::invalid_params(format!(
                    "Unsupported reasoning effort: {value}"
                )));
            }
            let response = link
                .request(DaemonCommand::SetThinkingLevel {
                    id: None,
                    active_session_id: daemon_session_id.to_string(),
                    level: value.to_string(),
                    rest: Map::default(),
                })
                .await
                .map_err(|error| WireConfigError::internal(error.to_string()))?;
            if !response.success {
                return Err(WireConfigError::internal(
                    response
                        .error
                        .unwrap_or_else(|| "the thinking level switch failed".to_string()),
                ));
            }
            Ok(())
        }
        _ => Err(WireConfigError::invalid_params(format!(
            "Invalid configuration option: {config_id}"
        ))),
    }
}

pub(super) async fn fetch_connection_state(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> Option<Value> {
    let response = link
        .request(DaemonCommand::GetConnectionState {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        })
        .await
        .ok()?;
    if !response.success {
        return None;
    }
    response.data
}

pub(super) async fn fetch_available_models(
    link: &Arc<DaemonLink>,
    active_session_id: &str,
) -> anyhow::Result<Vec<pa_types::ai::Model>> {
    let response = link
        .request(DaemonCommand::GetAvailableModels {
            id: None,
            active_session_id: active_session_id.to_string(),
            rest: Map::default(),
        })
        .await?;
    if !response.success {
        anyhow::bail!(response
            .error
            .unwrap_or_else(|| "model discovery failed".to_string()));
    }
    let models = response
        .data
        .and_then(|data| data.get("models").cloned())
        .unwrap_or(Value::Null);
    Ok(serde_json::from_value(models).unwrap_or_default())
}

pub(super) fn context_window_from_state(
    state: Option<&Value>,
    models: &[pa_types::ai::Model],
) -> u64 {
    if let Some(window) = state
        .and_then(|state| state.pointer("/contextUsage/contextWindow"))
        .and_then(Value::as_u64)
        .filter(|&window| window > 0)
    {
        return window;
    }
    if let Some(window) = state
        .and_then(|state| state.pointer("/model/contextWindow"))
        .and_then(Value::as_u64)
        .filter(|&window| window > 0)
    {
        return window;
    }
    if let Some(current) =
        state.and_then(|state| PickerModel::from_connection_state(&state["model"]))
    {
        if let Some(model) = models
            .iter()
            .find(|model| model.provider == current.provider && model.id == current.id)
        {
            if model.context_window > 0 {
                return model.context_window;
            }
        }
    }
    0
}

pub(super) fn picker_options_from_state(
    state: Option<&Value>,
    models: &[pa_types::ai::Model],
) -> Vec<SessionConfigOption> {
    let Some(state) = state else {
        return Vec::new();
    };
    let model = PickerModel::from_connection_state(&state["model"]);
    let thinking_level = state
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_string();
    let levels: Vec<String> = state
        .get("availableThinkingLevels")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    session_config_options(model, &thinking_level, &levels, models)
}

pub(super) async fn refresh_wire_config(
    link: &Arc<DaemonLink>,
    daemon_session_id: &str,
    config: &Arc<HostedConfig>,
    producer: &Arc<UpdateProducer>,
) -> Result<Vec<SessionConfigOption>, WireConfigError> {
    let Some(state) = fetch_connection_state(link, daemon_session_id).await else {
        return Err(WireConfigError::internal(
            "the post-apply refresh failed: the worker's live state could not be read",
        ));
    };
    let models = config.models.lock().await;
    let window = context_window_from_state(Some(&state), &models);
    if window > 0 {
        config
            .context_window
            .store(window, std::sync::atomic::Ordering::Relaxed);
    }
    let options = picker_options_from_state(Some(&state), &models);
    drop(models);
    publish_config_options(producer, &config.published, options.clone()).await;
    Ok(options)
}
