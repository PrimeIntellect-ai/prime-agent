use serde_json::Value;

use super::SelectionKey;

/// A summary field's non-empty string value.
fn get_str<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Format a model id the agents-view way: bare model id (after the last `/`)
/// plus `:level` when a non-`"off"` thinking level is active.
pub(crate) fn format_model_label(id: &str, thinking_level: Option<&str>) -> String {
    let bare = id.rsplit('/').next().unwrap_or(id);
    match thinking_level.filter(|level| !level.is_empty() && *level != "off") {
        Some(level) => format!("{bare}:{level}"),
        None => bare.to_string(),
    }
}

/// The model column text: the bare model id plus `:level` when a thinking level is active
/// ("off" reads as noise and stays bare).
pub(crate) fn session_model(summary: &Value) -> String {
    // Live workers publish the model object with `id`; seeded roster rows and saved-session
    // rows carry `modelId` (the persisted selector). Both read as the full model id.
    let Some(id) = get_str(summary, "model").or_else(|| {
        summary
            .get("model")
            .and_then(|model| model.get("id").or_else(|| model.get("modelId")))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    }) else {
        return "-".to_string();
    };
    format_model_label(id, get_str(summary, "thinkingLevel"))
}

#[must_use]
pub fn session_title(summary: &Value) -> String {
    let cwd_basename = get_str(summary, "cwd").map(|cwd| {
        std::path::Path::new(cwd)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    });
    for candidate in [
        get_str(summary, "sessionName"),
        get_str(summary, "firstMessage"),
        cwd_basename.as_deref(),
        get_str(summary, "sessionId"),
        get_str(summary, "id"),
    ] {
        let normalized = candidate
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if !normalized.is_empty() {
            return normalized;
        }
    }
    "Untitled agent".to_string()
}

/// The stable row identity of one summary (TS `getAgentsViewSummaryIdentity`):
/// the roster-qualified child id for subagents, else file, active, session.
#[must_use]
pub fn summary_identity(summary: &Value) -> String {
    let get = |field: &str| {
        summary
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if get("runtimeKind") == Some("subagent") && summary.get("rlmChildId").is_some() {
        return format!(
            "agent:{}",
            pa_types::daemon::agent_roster::roster_agent_id_for_summary(summary)
        );
    }
    if let Some(file) = get("sessionFile") {
        // The identity converges the two Windows string forms of one
        // session file (the same normalizer every join key rides - the
        // reply flow's row lookup must land on Windows too).
        return crate::agents_view_state::file_identity(file);
    }
    if let Some(active) = get("activeSessionId") {
        return format!("active:{active}");
    }
    format!("session:{}", get("sessionId").unwrap_or_default())
}

/// The selection key of one summary.
#[must_use]
pub fn selection_key(summary: &Value) -> SelectionKey {
    let get = |field: &str| {
        summary
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    SelectionKey {
        session_id: get("sessionId"),
        active_session_id: get("activeSessionId"),
    }
}
