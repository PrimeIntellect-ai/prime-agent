//! The Decision API's shared decision path: the `decisionModel`
//! settings reference resolved through the model registry exactly like
//! `imageModel`, one decision request (state + one typed choice question)
//! served in a single pass, and the answer protocol (choice, confidence,
//! per-action probabilities). The decision child spawned by
//! `rlm.spawn(kind="decision")` runs every message through this path; the
//! model may be an ordinary chat model (one completion over the decision
//! prompt) or a structured-decision endpoint (`api: "systemone"`, Prime
//! Inference's `/systemone`), whose transport lives here — internal to the
//! decision path, never a registered provider. The setting is the gate:
//! unset (or unresolvable) and every decision refuses with an actionable
//! message naming the setting.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, bail};
use pa_types::ai::{ModelInput, StopReason};
use serde_json::{json, Value};

use super::semantic_edges::{side_request_headers, RequestPurpose, SemanticEdgeRecorder};
use crate::models::{find_exact_model_reference_match, ModelRegistry};

/// The default decision instructions (the choice question's default).
const DEFAULT_INSTRUCTIONS: &str =
    "Choose the next action that best advances the goal given the observation.";
/// One decision's output budget: the answer is a single small JSON object.
const DECISION_MAX_TOKENS: u64 = 512;
/// One decision call's wall-clock bound.
const DECISION_TIMEOUT_MS: u64 = 30_000;
/// The request's image cap.
const MAX_IMAGES: usize = 4;
/// The error body's bounded excerpt.
const ERROR_BODY_CHARS: usize = 500;

/// One parsed decision request: what the decision model is asked.
#[derive(Debug, Clone)]
struct DecisionRequest {
    state: Value,
    instructions: String,
    /// (action name, when it applies), in request order.
    criteria: Vec<(String, String)>,
    /// (mime type, base64 data) data-URL images, at most [`MAX_IMAGES`].
    images: Vec<(String, String)>,
}

/// Validate one decision request body into a [`DecisionRequest`].
fn parse_decision_request(
    mut request: serde_json::Map<String, Value>,
) -> anyhow::Result<DecisionRequest> {
    if let Some(model) = request.remove("model") {
        if !model.is_null() {
            bail!(
                "The decision model comes from the decisionModel setting; the \
                 request carries no model (got {model})."
            );
        }
    }
    let unknown: Vec<String> = request
        .keys()
        .filter(|key| !matches!(key.as_str(), "state" | "questions" | "images"))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        bail!(
            "decision requests carry unsupported fields: {}. Only \"state\", \"questions\", and \
             \"images\" are allowed.",
            unknown
                .iter()
                .map(|key| format!("{key:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let state = request
        .get("state")
        .cloned()
        .ok_or_else(|| anyhow!("a decision request needs a \"state\" value"))?;
    let Some(question) = request
        .get("questions")
        .and_then(Value::as_object)
        .and_then(|questions| questions.get("action"))
        .cloned()
    else {
        bail!("a decision request needs a \"questions\" object with an \"action\" question");
    };
    if let Some(kind) = question.get("type") {
        if kind != "choice" {
            bail!(
                "the \"action\" question must have type \"choice\", not {kind}. The Decision API \
                 serves one action choice per request."
            );
        }
    }
    let instructions = match question.get("instructions") {
        None | Some(Value::Null) => DEFAULT_INSTRUCTIONS.to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => {
            bail!("the \"action\" question's instructions must be a string, not {other}.")
        }
    };
    let Some(criteria_value) = question.get("criteria").and_then(Value::as_object) else {
        bail!(
            "the \"action\" question needs a \"criteria\" object of action names to descriptions"
        );
    };
    if criteria_value.is_empty() {
        bail!("the \"action\" question's \"criteria\" object is empty; a decision needs actions to choose from");
    }
    let mut criteria = Vec::with_capacity(criteria_value.len());
    for (name, applies) in criteria_value {
        let Some(when) = applies.as_str() else {
            bail!("the \"criteria\" entry {name:?} must be a string describing when the action applies, not {applies}");
        };
        if name.is_empty() {
            bail!("the \"criteria\" object has an empty action name");
        }
        criteria.push((name.clone(), when.to_string()));
    }
    let mut images = Vec::new();
    match request.get("images") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            if list.len() > MAX_IMAGES {
                bail!(
                    "a decision carries at most {MAX_IMAGES} images, got {}",
                    list.len()
                );
            }
            for image in list {
                let Some(url) = image.as_str() else {
                    bail!("decision images must be data URL strings like \"data:image/png;base64,...\", got {image}");
                };
                images.push(parse_image_data_url(url)?);
            }
        }
        Some(other) => {
            bail!("decision \"images\" must be an array of data URL strings, not {other}.")
        }
    }
    Ok(DecisionRequest {
        state,
        instructions,
        criteria,
        images,
    })
}

/// Split one `data:<mime>;base64,<data>` URL into its parts.
fn parse_image_data_url(url: &str) -> anyhow::Result<(String, String)> {
    let invalid =
        || anyhow!("decision images must be data URL strings like \"data:image/png;base64,...\"");
    let (header, data) = url.split_once(',').ok_or_else(invalid)?;
    if !header.starts_with("data:image/") || !header.ends_with(";base64") {
        return Err(invalid());
    }
    let mime = header
        .strip_prefix("data:")
        .and_then(|rest| rest.strip_suffix(";base64"))
        .ok_or_else(invalid)?;
    if mime.is_empty() || data.is_empty() {
        return Err(invalid());
    }
    Ok((mime.to_string(), data.to_string()))
}

/// The actionable refusal when `decisionModel` is unset.
fn unconfigured_message() -> String {
    "decisionModel is not set in settings.json. Set it to the decision model \
     reference (\"provider/model-id\" or a bare id), e.g. \"prime-inference/clef\"."
        .to_string()
}

/// The actionable refusal when the configured reference does not resolve to
/// an available, authenticated model (the `imageModel` refusal shape).
fn unusable_message(reference: &str) -> String {
    format!(
        "decisionModel \"{reference}\" could not be resolved to an available, \
         authenticated model.\n\nFix the decisionModel setting (settings.json) or \
         authenticate the provider, then retry the decision."
    )
}

/// The resolved decision model: the settings reference resolved through
/// the registry exactly like `imageModel` routing. The model selection and
/// the registry that resolved it live for the engine's lifetime; the
/// request auth does not — every decision reloads the registry's auth
/// store and resolves the credential again, and rereads the settings for
/// `images.blockImages`.
pub struct ResolvedDecisionModel {
    model: pa_types::ai::Model,
    registry: Arc<Mutex<ModelRegistry>>,
    settings: crate::settings::SettingsManager,
}

impl ResolvedDecisionModel {
    /// The model's full selector, for prompts, status rows, and replies.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}/{}", self.model.provider, self.model.id)
    }

    /// The transcript-row halves: the provider and the model id.
    #[must_use]
    pub fn provider_and_id(&self) -> (&str, &str) {
        (&self.model.provider, &self.model.id)
    }

    /// The model's api identifier (its transport family): the typed
    /// assistant rows carry it.
    #[must_use]
    pub fn api(&self) -> &str {
        &self.model.api
    }

    /// One decision call's request auth, resolved fresh the way the chat
    /// path resolves each provider call: the registry reloads its auth
    /// store, so a key rotated by another process or an OAuth token
    /// refreshed at expiry serves instead of the engine-start key, and a
    /// failed read keeps the last read's data. A failed OAuth refresh
    /// refuses with the registry's own sentence. The blocking auth reads
    /// (and any refresh) run off the executor; `deadline` bounds the wait,
    /// not the work — a timed-out resolution keeps running on the blocking
    /// pool.
    async fn resolve_request_auth(
        &self,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<crate::models::ResolvedRequestAuth> {
        let registry = Arc::clone(&self.registry);
        let model = self.model.clone();
        let resolution = tokio::task::spawn_blocking(move || {
            let mut registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            registry.auth.reload();
            registry.get_api_key_and_headers(&model, None)
        });
        let auth = tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            resolution,
        )
        .await
        .map_err(|_| anyhow!("the decision model request auth timed out"))?
        .map_err(|error| anyhow!("the decision auth resolution failed: {error}"))?;
        if !auth.ok {
            bail!(
                "{}",
                auth.error
                    .unwrap_or_else(|| unusable_message(&self.label()))
            );
        }
        Ok(auth)
    }
}

/// Resolve `decisionModel` through the model registry:
/// the reference must match an available (authenticated) model, and its
/// request auth comes from the registry's merged resolution. The decision
/// engine calls this once at engine start and keeps the model selection
/// and the registry for every decision; the request auth is re-resolved
/// per decision.
///
/// # Errors
///
/// Returns the unset/unresolvable-setting refusal.
pub fn resolve_decision_model(
    cwd: &Path,
    agent_dir: &Path,
) -> Result<ResolvedDecisionModel, String> {
    let settings = crate::settings::SettingsManager::create(cwd, agent_dir);
    let reference = settings
        .settings()
        .decision_model
        .clone()
        .and_then(|reference| {
            let trimmed = reference.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .ok_or_else(unconfigured_message)?;
    let auth = crate::auth::AuthStorage::create(agent_dir);
    let mut registry = ModelRegistry::create(auth, agent_dir.join("models.json"));
    let available = registry.get_available();
    let available: Vec<pa_types::ai::Model> = available.into_iter().cloned().collect();
    let model = find_exact_model_reference_match(&reference, &available)
        .ok_or_else(|| unusable_message(&reference))?;
    let model = model.clone();
    let resolved = registry.get_api_key_and_headers(&model, None);
    if !resolved.ok {
        return Err(unusable_message(&reference));
    }
    Ok(ResolvedDecisionModel {
        model,
        registry: Arc::new(Mutex::new(registry)),
        settings,
    })
}

/// The system prompt every ordinary (non-structured) decision model runs
/// with: the answer protocol.
const DECISION_SYSTEM_PROMPT: &str = "You are System 1, the decision model of a real-time control \
loop. Each request gives one situation (the state) and the actions available. Pick exactly one \
action and reply with a single JSON object, nothing else:\n\n{\"action\": {\"choice\": \
\"<one action name>\", \"confidence\": <number 0 to 1>, \"probabilities\": {\"<action name>\": \
<number>, ...}}}\n\n\"choice\" must be one of the request's action names. \"confidence\" is how \
confident you are that the choice is best. \"probabilities\" assigns a share to the action names. \
Reply with JSON only: no prose, no markdown, no code fences.";

/// The user half of one decision request.
fn decision_user_text(request: &DecisionRequest) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(256);
    let _ = write!(text, "Instructions: {}", request.instructions);
    let _ = write!(text, "\n\nActions:");
    for (name, applies) in &request.criteria {
        let _ = write!(text, "\n- {name}: {applies}");
    }
    let state =
        serde_json::to_string_pretty(&request.state).unwrap_or_else(|_| request.state.to_string());
    let _ = write!(
        text,
        "\n\nState:\n{state}\n\nReply with one JSON object: {{\"action\": {{\"choice\": one \
         action name, \"confidence\": 0 to 1, \"probabilities\": {{action name: probability}}}}}}"
    );
    text
}

/// Build the completion context for one decision request: one user message
/// (text plus image blocks for vision-capable models).
fn build_decision_context(request: &DecisionRequest) -> pa_types::ai::Context {
    let content = if request.images.is_empty() {
        pa_types::ai::UserContent::Text(decision_user_text(request))
    } else {
        let mut blocks = vec![pa_types::ai::UserContentBlock::Text(
            pa_types::ai::TextContent {
                text: decision_user_text(request),
                text_signature: None,
                rest: serde_json::Map::default(),
            },
        )];
        for (mime, data) in &request.images {
            blocks.push(pa_types::ai::UserContentBlock::Image(
                pa_types::ai::ImageContent {
                    data: data.clone(),
                    mime_type: mime.clone(),
                    rest: serde_json::Map::default(),
                },
            ));
        }
        pa_types::ai::UserContent::Blocks(blocks)
    };
    pa_types::ai::Context {
        system_prompt: Some(DECISION_SYSTEM_PROMPT.to_string()),
        messages: vec![pa_types::ai::Message::User(pa_types::ai::UserMessage {
            content,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })],
        tools: None,
    }
}

/// The protocol asks for JSON only; tolerate a fenced or chatty reply by
/// slicing to the outermost object before repair-parsing.
fn parse_reply_json(raw: &str) -> anyhow::Result<Value> {
    let candidate = match (raw.find('{'), raw.rfind('}')) {
        (Some(start), Some(end)) if end > start => &raw[start..=end],
        _ => raw,
    };
    pa_ai::parse_json_with_repair(candidate)
        .map_err(|error| anyhow!("the decision model's reply was not valid JSON ({error}): {raw}"))
}

/// Parse the model's reply into the `answers.action` object: the choice must
/// name one of the requested actions; confidence clamps to `0..=1`.
fn parse_decision_answer(reply: &str, criteria: &[(String, String)]) -> anyhow::Result<Value> {
    decision_answer(&parse_reply_json(reply.trim())?, criteria)
}

/// Validate the parsed `answers` value into its `action` object: the choice
/// must name one of the requested actions; confidence clamps to `0..=1`;
/// probabilities must be finite, within `0..=1`, and named among the
/// requested actions — a share outside that contract refuses the answer
/// instead of passing a degenerate choice through.
fn decision_answer(answers: &Value, criteria: &[(String, String)]) -> anyhow::Result<Value> {
    let actions: Vec<&str> = criteria.iter().map(|(name, _)| name.as_str()).collect();
    let Some(answer) = answers.get("action").and_then(Value::as_object) else {
        bail!("the decision model's reply has no \"action\" object: {answers}");
    };
    let Some(choice) = answer.get("choice").and_then(Value::as_str) else {
        bail!("the decision model's reply has no \"action\".\"choice\" string: {answers}");
    };
    if !actions.contains(&choice) {
        bail!(
            "the decision model chose {choice:?}, which is not one of the requested actions: {}",
            actions.join(", ")
        );
    }
    let confidence = answer
        .get("confidence")
        .and_then(Value::as_f64)
        .and_then(finite_or_none)
        .map(|confidence| confidence.clamp(0.0, 1.0));
    let probabilities = match answer.get("probabilities").and_then(Value::as_object) {
        Some(entries) => {
            let mut parsed = serde_json::Map::new();
            for (name, share) in entries {
                if !actions.contains(&name.as_str()) {
                    bail!(
                        "the decision model returned a probability for unrequested action {name:?}"
                    );
                }
                let Some(value) = share.as_f64().and_then(finite_or_none) else {
                    bail!("the decision model returned an invalid probability for action {name:?}");
                };
                if !(0.0..=1.0).contains(&value) {
                    bail!(
                        "the decision model returned an out-of-range probability for action {name:?}"
                    );
                }
                parsed.insert(name.clone(), json!(value));
            }
            Value::Object(parsed)
        }
        None => Value::Null,
    };
    Ok(json!({
        "choice": choice,
        "confidence": confidence,
        "probabilities": probabilities,
    }))
}

/// `None` for non-finite numbers, so no `NaN`/`Infinity` crosses the bridge.
fn finite_or_none(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// The api identifier of the System One structured-decision protocol: the
/// decision request body POSTs to the model's baseUrl + `/systemone` and
/// the reply envelope carries the answers (Prime Inference's hosted clef).
const SYSTEMONE_API: &str = "systemone";

/// Cancels the provider's detached task when the decision serve drops its
/// reader — its own timeout, or a caller aborting the race — so the
/// orphaned request releases its response and its connection instead of
/// running on.
struct CancelOnDrop(tokio_util::sync::CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// A completed decision call whose reply the answer validation refused.
/// The call still spent its tokens, so the refusal carries the reply and
/// the call's usage: the decision child keeps them as the turn's row, and
/// the cost ledger bills the call like an answered one.
#[derive(Debug)]
pub struct RefusedDecisionReply {
    pub reply: String,
    pub usage: pa_types::ai::Usage,
    refusal: anyhow::Error,
}

impl std::fmt::Display for RefusedDecisionReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.refusal)
    }
}

impl std::error::Error for RefusedDecisionReply {}

/// One served decision: the validated `answers.action` object and the
/// call's usage, which the decision child's answer rows carry so the cost
/// ledger bills the call.
#[derive(Debug)]
pub struct ServedDecision {
    pub action: Value,
    pub usage: pa_types::ai::Usage,
}

/// Serve one decision request with the resolved model: one non-streaming
/// completion, parsed into the served decision. Structured-decision
/// (`api: "systemone"`) models speak the native protocol; every other model
/// answers the decision prompt over the ordinary chat transports.
async fn serve_decision(
    resolved: &ResolvedDecisionModel,
    request: &DecisionRequest,
    recorder: Option<&SemanticEdgeRecorder>,
) -> anyhow::Result<ServedDecision> {
    // One wall-clock budget for the whole call: the auth resolution and
    // the completion share this deadline, so a slow credential phase
    // leaves the completion only what remains.
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(DECISION_TIMEOUT_MS);
    // This call's credential, resolved at request time: the model
    // selection stays cached for the engine's lifetime, the auth does
    // not.
    let mut auth = resolved.resolve_request_auth(deadline).await?;
    auth.headers = side_request_headers(recorder, RequestPurpose::Decision, auth.headers);
    if resolved.model.api == SYSTEMONE_API {
        return serve_systemone(resolved, &auth, deadline, request).await;
    }
    let context = build_decision_context(request);
    // The request's cancellation token: the guard above cancels it when
    // this serve drops, wherever the drop comes from.
    let signal = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = CancelOnDrop(signal.clone());
    let options = pa_ai::types::SimpleStreamOptions::from_base(pa_ai::types::StreamOptions {
        max_tokens: Some(DECISION_MAX_TOKENS),
        timeout_ms: Some(DECISION_TIMEOUT_MS),
        signal: Some(signal.clone()),
        api_key: auth.api_key.clone(),
        headers: auth
            .headers
            .as_ref()
            .map(|headers| headers.clone().into_iter().collect()),
        ..Default::default()
    });
    // The per-call request model (the xAI credential-class shape): the
    // resolution may serve a different model shape than the engine-start
    // selection, exactly like the chat path's per-request target.
    let request_model = auth
        .request_model
        .clone()
        .unwrap_or_else(|| resolved.model.clone());
    // `timeout_ms` bounds only the request send; the wrap bounds the whole
    // completion, so a stalled body stream is dropped and answered with the
    // timeout error instead of holding the decision forever. The wrap
    // carries the deadline's REMAINING budget: the auth phase and the
    // completion share one wall-clock bound.
    let response = if let Ok(result) = tokio::time::timeout(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        pa_ai::complete_simple(&request_model, &context, Some(options)),
    )
    .await
    {
        result.map_err(|error| anyhow!("the decision model request failed: {error:?}"))?
    } else {
        bail!("the decision model request timed out");
    };
    match response.stop_reason {
        StopReason::Error => bail!(
            "the decision model call failed: {}",
            response
                .error_message
                .unwrap_or_else(|| "unknown provider error".to_string())
        ),
        StopReason::Aborted => bail!("the decision model call was aborted"),
        _ => {}
    }
    let reply = response
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let action = if reply.trim().is_empty() {
        Err(anyhow!("the decision model returned an empty reply"))
    } else {
        parse_decision_answer(&reply, &request.criteria)
    }
    .map_err(|refusal| RefusedDecisionReply {
        reply,
        usage: response.usage,
        refusal,
    })?;
    Ok(ServedDecision {
        action,
        usage: response.usage,
    })
}

/// Serve one decision over the System One structured-decision protocol: the
/// request body POSTs verbatim to the model's baseUrl + `/systemone` with
/// the merged request auth, and the reply envelope
/// (`{"model": ..., "answers": {"action": ...}}`) passes through the same
/// answer validation. The transport is internal to the decision path — it
/// is never a registered provider — and rides pa-ai's shared HTTP client,
/// so consecutive decisions reuse one pool and one TLS handshake instead
/// of paying a client build's trust-store reload per call.
async fn serve_systemone(
    resolved: &ResolvedDecisionModel,
    auth: &crate::models::ResolvedRequestAuth,
    deadline: tokio::time::Instant,
    request: &DecisionRequest,
) -> anyhow::Result<ServedDecision> {
    let mut criteria = serde_json::Map::new();
    for (name, applies) in &request.criteria {
        criteria.insert(name.clone(), json!(applies));
    }
    let mut body = json!({
        "state": request.state,
        "questions": { "action": {
            "type": "choice",
            "instructions": request.instructions,
            "criteria": Value::Object(criteria),
        } },
        "model": resolved.model.id,
    });
    if !request.images.is_empty() {
        body["images"] = Value::Array(
            request
                .images
                .iter()
                .map(|(mime, data)| json!(format!("data:{mime};base64,{data}")))
                .collect::<Vec<_>>(),
        );
    }
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        "application/json".parse().expect("content-type header"),
    );
    if let Some(api_key) = auth.api_key.as_deref() {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}")) {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
    }
    for (name, value) in auth.headers.as_ref().into_iter().flatten() {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    let url = format!(
        "{}/systemone",
        resolved.model.base_url.trim_end_matches('/')
    );
    // The deadline's remaining budget bounds the whole HTTP leg
    // (reqwest's timeout covers the body read too).
    let response = pa_ai::utils::shared_http_client()
        .post(&url)
        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(|error| anyhow!("the decision model request failed: {error}"))?;
    let status = response.status();
    let reply = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail: String = reply.chars().take(ERROR_BODY_CHARS).collect();
        bail!("the decision model call failed: systemone returned HTTP {status}: {detail}");
    }
    if reply.trim().is_empty() {
        bail!("the decision model returned an empty reply");
    }
    let raw = reply.trim();
    let parsed = parse_reply_json(raw)?;
    // The endpoint's usage — clef's two token counts
    // — maps into the typed `Usage` the cost ledger bills: the raw
    // `{"input_tokens", "output_tokens"}` shape deserializes as no
    // usage at all, so every clef decision would read as a free call.
    // The mapped usage is priced through the resolved model like any
    // chat completion, so the decision child's answer rows carry real
    // cost. A refused answer carries the same usage.
    let usage = {
        let endpoint = parsed.get("usage");
        let input = endpoint
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = endpoint
            .and_then(|usage| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut usage = pa_types::ai::Usage {
            input,
            output,
            total_tokens: input + output,
            ..Default::default()
        };
        pa_ai::models::calculate_cost(&resolved.model, &mut usage, None);
        usage
    };
    let action = parsed
        .get("answers")
        .ok_or_else(|| anyhow!("the decision model's reply has no \"answers\" object: {raw}"))
        .and_then(|answers| decision_answer(answers, &request.criteria))
        .map_err(|refusal| RefusedDecisionReply {
            reply: raw.to_string(),
            usage,
            refusal,
        })?;
    Ok(ServedDecision { action, usage })
}

/// The settings decision model's resolved selector (`"provider/id"`):
/// the spawn seam uses this for the decision child's model, refusing with
/// the same actionable messages as a decision when the setting is unset or
/// unresolvable.
///
/// # Errors
///
/// Returns the unset/unresolvable-setting refusal.
pub fn decision_model_selector(cwd: &Path, agent_dir: &Path) -> Result<String, String> {
    resolve_decision_model(cwd, agent_dir).map(|resolved| resolved.label())
}

/// Serve one decision request with an already-resolved decision model:
/// validate the request body, then run one provider completion. The
/// decision engine resolves the model selection once at start and passes
/// it here; the request auth is resolved again for every call, so an
/// expired credential never replays the engine-start key. `recorder` is the
/// decision child's, which gives the call its request id.
///
/// # Errors
///
/// Returns the request or provider failure as an actionable message.
pub async fn serve_decision_request(
    request: Value,
    resolved: &ResolvedDecisionModel,
    recorder: Option<&SemanticEdgeRecorder>,
) -> anyhow::Result<ServedDecision> {
    let Value::Object(request) = request else {
        bail!("a decision request needs a request object");
    };
    let request = parse_decision_request(request)?;
    if !request.images.is_empty() && resolved.settings.reopen().get_block_images() {
        bail!("{}", super::image_gate::IMAGES_BLOCKED_MESSAGE);
    }
    if !request.images.is_empty() && !resolved.model.input.contains(&ModelInput::Image) {
        bail!(
            "{} does not accept image input, so decisions cannot carry images. Drop \
             the images, or set decisionModel to a vision-capable model.",
            resolved.label()
        );
    }
    serve_decision(resolved, &request, recorder).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_engine::semantic_edges::SemanticEdgeIdentity;
    use serde_json::json;
    use std::path::Path;

    /// Serve one decision synchronously over the fixture dirs.
    async fn decide(request: Value, dir: &Path) -> anyhow::Result<ServedDecision> {
        let resolved = resolve_decision_model(dir, dir).map_err(anyhow::Error::msg)?;
        serve_decision_request(request, &resolved, None).await
    }

    /// A fixture agent dir: settings.json naming the decision model and a
    /// custom registry provider carrying it.
    fn fixture_agent_dir(
        dir: &Path,
        decision_model: Option<&str>,
        model_input: &str,
    ) -> anyhow::Result<()> {
        let settings = match decision_model {
            Some(model) => json!({ "decisionModel": model }),
            None => json!({}),
        };
        std::fs::write(dir.join("settings.json"), settings.to_string())?;
        std::fs::write(
            dir.join("models.json"),
            format!(
                r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "https://fixture.example", "apiKey": "fixture-key",
                    "api": "faux-decision", "models": [
                        {{ "id": "decision-model", "input": {model_input} }}
                    ]
                }} }} }}"#
            ),
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn decisions_refuse_while_the_setting_is_missing_or_unusable() {
        let dir = tempfile::tempdir().unwrap();
        fixture_agent_dir(
            dir.path(),
            Some("fixture-decisions/decision-model"),
            r#"["text"]"#,
        )
        .unwrap();
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice",
            "criteria": { "left": "go left" }
        } } });
        let error =
            |request: Value| async { decide(request, dir.path()).await.unwrap_err().to_string() };
        // An unset reference and an unresolvable one name the setting.
        fixture_agent_dir(dir.path(), None, r#"["text"]"#).unwrap();
        assert_eq!(
            error(request.clone()).await,
            "decisionModel is not set in settings.json. Set it to the decision model \
             reference (\"provider/model-id\" or a bare id), e.g. \"prime-inference/clef\"."
        );
        fixture_agent_dir(dir.path(), Some("no-such/model"), r#"["text"]"#).unwrap();
        let refusal = error(request.clone()).await;
        assert!(
            refusal.starts_with(
                "decisionModel \"no-such/model\" could not be resolved to an \
                 available, authenticated model."
            ),
            "{refusal}"
        );
        assert!(
            refusal.contains("or authenticate the provider"),
            "the refusal names the recovery: {refusal}"
        );
        // A configured but unauthenticated reference is unusable too: the
        // provider has no key, so the model never becomes available.
        std::fs::write(
            dir.path().join("models.json"),
            r#"{ "providers": { "fixture-decisions": {
                "baseUrl": "https://fixture.example", "api": "faux-decision",
                "models": [ { "id": "decision-model", "input": ["text"] } ]
            } } }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            json!({ "decisionModel": "decision-model" }).to_string(),
        )
        .unwrap();
        assert!(
            error(request).await.contains("could not be resolved"),
            "an unauthenticated reference must refuse, not call a provider"
        );
    }

    #[tokio::test]
    async fn decision_requests_validate_before_any_resolution() {
        let dir = tempfile::tempdir().unwrap();
        fixture_agent_dir(
            dir.path(),
            Some("fixture-decisions/decision-model"),
            r#"["text"]"#,
        )
        .unwrap();
        let error =
            |request: Value| async { decide(request, dir.path()).await.unwrap_err().to_string() };
        assert_eq!(
            error(json!("plain text")).await,
            "a decision request needs a request object"
        );
        let good_question = json!({ "type": "choice", "criteria": { "left": "go left" } });
        let with_question =
            |question: Value| json!({ "state": {}, "questions": { "action": question } });
        assert_eq!(
            error(json!({ "state": {}, "questions": { "move": good_question } })).await,
            "a decision request needs a \"questions\" object with an \"action\" question"
        );
        assert_eq!(
            error(with_question(json!({ "type": "rank", "criteria": {} }))).await,
            "the \"action\" question must have type \"choice\", not \"rank\". The Decision API \
             serves one action choice per request."
        );
        assert_eq!(
            error(with_question(json!({ "type": "choice", "criteria": {} }))).await,
            "the \"action\" question's \"criteria\" object is empty; a decision needs actions to \
             choose from"
        );
        assert_eq!(
            error(with_question(
                json!({ "type": "choice", "criteria": { "left": 7 } })
            ))
            .await,
            "the \"criteria\" entry \"left\" must be a string describing when the action applies, \
             not 7"
        );
        assert_eq!(
            error(json!({ "state": {}, "model": "jev-latest" })).await,
            "The decision model comes from the decisionModel setting; the request \
             carries no model (got \"jev-latest\")."
        );
        assert_eq!(
            error(json!({ "state": {}, "hint": true })).await,
            "decision requests carry unsupported fields: \"hint\". Only \"state\", \"questions\", \
             and \"images\" are allowed."
        );
        assert_eq!(
            error(json!({ "questions": { "action": good_question } })).await,
            "a decision request needs a \"state\" value"
        );
        let images = |list: Value| json!({ "state": {}, "questions": { "action": good_question }, "images": list });
        assert_eq!(
            error(images(json!([
                "data:image/png;base64,AA==",
                "not-a-data-url"
            ])))
            .await,
            "decision images must be data URL strings like \"data:image/png;base64,...\""
        );
        let five: Vec<&str> = (0..5).map(|_| "data:image/png;base64,AA==").collect();
        assert_eq!(
            error(images(json!(five))).await,
            "a decision carries at most 4 images, got 5"
        );
    }

    #[tokio::test]
    async fn decisions_refuse_images_on_a_text_only_model() {
        let dir = tempfile::tempdir().unwrap();
        fixture_agent_dir(
            dir.path(),
            Some("fixture-decisions/decision-model"),
            r#"["text"]"#,
        )
        .unwrap();
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
        let error = decide(request, dir.path()).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "fixture-decisions/decision-model does not accept image input, so decisions cannot \
             carry images. Drop the images, or set decisionModel to a \
             vision-capable model."
        );
    }

    #[tokio::test]
    async fn decisions_refuse_images_while_images_are_blocked() {
        let dir = tempfile::tempdir().unwrap();
        fixture_agent_dir(
            dir.path(),
            Some("fixture-decisions/decision-model"),
            r#"["text", "image"]"#,
        )
        .unwrap();
        let resolved = resolve_decision_model(dir.path(), dir.path()).unwrap();
        crate::settings::SettingsManager::create(dir.path(), dir.path())
            .set_block_images(true)
            .unwrap();
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
        let error = serve_decision_request(request, &resolved, None)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, super::super::image_gate::IMAGES_BLOCKED_MESSAGE);
    }

    /// Each decision resolves its request credential at serve time: a
    /// credential another process writes to auth.json after the engine
    /// resolved the model (a rotated key, the visible half of the refresh
    /// the auth-store tests pin) serves the new value instead of replaying
    /// the engine-start key.
    #[tokio::test]
    async fn each_decision_serves_the_credential_resolved_at_request_time() {
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                api: Some("faux-decision-auth".to_string()),
                provider: Some("fixture-decisions".to_string()),
                models: Some(vec![pa_ai::faux::FauxModelDefinition {
                    id: "decision-model".to_string(),
                    input: Some(vec![ModelInput::Text]),
                    ..Default::default()
                }]),
                ..Default::default()
            });
        let dir = tempfile::tempdir().unwrap();
        let models_json = |api_key: &str| {
            format!(
                r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "https://fixture.example", "apiKey": "{api_key}",
                    "api": "faux-decision-auth", "models": [
                        {{ "id": "decision-model", "input": ["text"] }}
                    ]
                }} }} }}"#
            )
        };
        std::fs::write(
            dir.path().join("settings.json"),
            json!({ "decisionModel": "decision-model" }).to_string(),
        )
        .unwrap();
        std::fs::write(dir.path().join("models.json"), models_json("fixture-key")).unwrap();
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                r#"{"action": {"choice": "left"}}"#,
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        registration.set_repeat_last_response(true);
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left" }
        } } });
        // The engine resolves the model ONCE; both decisions serve
        // through the same resolved model, the engine-lifetime shape.
        let resolved = resolve_decision_model(dir.path(), dir.path()).unwrap();
        serve_decision_request(request.clone(), &resolved, None)
            .await
            .unwrap();
        // Another process stores a key for the provider between the two
        // decisions; the stored credential outranks the models.json key.
        std::fs::write(
            dir.path().join("auth.json"),
            json!({ "fixture-decisions": { "type": "api_key", "key": "fixture-key-rotated" } })
                .to_string(),
        )
        .unwrap();
        serve_decision_request(request, &resolved, None)
            .await
            .unwrap();
        // The faux provider records the api key each decision sent.
        assert_eq!(
            registration.received_api_keys(),
            vec![
                Some("fixture-key".to_string()),
                Some("fixture-key-rotated".to_string()),
            ],
            "each decision must send the credential resolved at request time"
        );
    }

    /// The timeout cancels the in-flight provider request, not just this
    /// reader: the request carries a cancellation token (the factory step
    /// captures it), and the timeout that drops the completion future
    /// cancels it, so the detached provider task stops instead of holding
    /// the response and its connection.
    #[tokio::test(start_paused = true)]
    async fn decision_timeouts_cancel_the_in_flight_provider_request() {
        // A private api name: the faux provider registry is global, so a
        // shared name would race the other decision tests' response queues.
        let registration =
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                api: Some("faux-decision-cancel".to_string()),
                provider: Some("fixture-decisions".to_string()),
                models: Some(vec![pa_ai::faux::FauxModelDefinition {
                    id: "decision-model".to_string(),
                    input: Some(vec![ModelInput::Text]),
                    ..Default::default()
                }]),
                // The paced answer streams for far longer than the decision
                // bound, the way a slow body stream does.
                tokens_per_second: Some(0.1),
                ..Default::default()
            });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            json!({ "decisionModel": "decision-model" }).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models.json"),
            r#"{ "providers": { "fixture-decisions": {
                "baseUrl": "https://fixture.example", "apiKey": "fixture-key",
                "api": "faux-decision-cancel", "models": [
                    { "id": "decision-model", "input": ["text"] }
                ]
            } } }"#,
        )
        .unwrap();
        // The factory captures the request's cancellation token and returns
        // an answer whose pacing holds the stream past the bound.
        let captured = std::sync::Arc::new(std::sync::Mutex::new(
            Option::<tokio_util::sync::CancellationToken>::None,
        ));
        let capture_writer = std::sync::Arc::clone(&captured);
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
            std::sync::Arc::new(
                move |_context: &pa_ai::types::Context,
                      options: Option<&pa_ai::types::StreamOptions>,
                      _call: u64,
                      _model: &pa_types::ai::Model| {
                    *capture_writer.lock().unwrap() =
                        options.and_then(|options| options.signal.clone());
                    Ok(pa_ai::faux::faux_assistant_text_message(
                        r#"{"action": {"choice": "left"}}"#,
                        pa_ai::faux::FauxAssistantMessageOptions::default(),
                    ))
                },
            ),
        )]);
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": { "left": "go left" }
        } } });
        let error = decide(request, dir.path()).await.unwrap_err().to_string();
        assert_eq!(error, "the decision model request timed out");
        // The completion future is dropped; the token is the only cancellation
        // the detached provider task ever sees, so the timeout must have
        // cancelled it.
        let signal = captured
            .lock()
            .unwrap()
            .clone()
            .expect("the decision request carries a cancellation token");
        assert!(
            signal.is_cancelled(),
            "the decision timeout must cancel the in-flight provider request"
        );
    }

    /// One decision round trip through the registry resolution and the
    /// ordinary chat transports, with the faux provider standing in for
    /// the wire: the answer's contract (choice, confidence, probabilities)
    /// and the request's reach (actions, state, images, key) are pinned.
    #[tokio::test]
    async fn decisions_serve_one_round_trip_through_the_registry_and_provider() {
        static FAUX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let registration = {
            let _guard = FAUX_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pa_ai::faux::register_faux_provider(pa_ai::faux::RegisterFauxProviderOptions {
                api: Some("faux-decision".to_string()),
                provider: Some("fixture-decisions".to_string()),
                models: Some(vec![pa_ai::faux::FauxModelDefinition {
                    id: "decision-model".to_string(),
                    input: Some(vec![ModelInput::Text, ModelInput::Image]),
                    ..Default::default()
                }]),
                ..Default::default()
            })
        };
        let dir = tempfile::tempdir().unwrap();
        fixture_agent_dir(dir.path(), Some("decision-model"), r#"["text", "image"]"#).unwrap();

        // The served reply names an unrequested action: the refusal proves
        // the criteria reached the parse and the choice check is enforced.
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Message(
            pa_ai::faux::faux_assistant_text_message(
                r#"{"action": {"choice": "jump", "confidence": 0.9}}"#,
                pa_ai::faux::FauxAssistantMessageOptions::default(),
            ),
        )]);
        let request = json!({ "state": { "x": 1 }, "questions": { "action": {
            "type": "choice", "instructions": "Track the target",
            "criteria": { "left": "go left", "right": "go right" }
        } } });
        let error = decide(request, dir.path()).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "the decision model chose \"jump\", which is not one of the requested actions: left, \
             right"
        );

        // The good path: a fenced reply with an out-of-range confidence,
        // normalized by the decision path.
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_writer = std::sync::Arc::clone(&seen);
        registration.set_responses(vec![pa_ai::faux::FauxResponseStep::Factory(
            std::sync::Arc::new(
                move |context: &pa_ai::types::Context,
                      options: Option<&pa_ai::types::StreamOptions>,
                      _call: u64,
                      model: &pa_types::ai::Model| {
                    let mut text = String::new();
                    for message in &context.messages {
                        if let pa_types::ai::Message::User(user) = message {
                            match &user.content {
                                pa_types::ai::UserContent::Text(content) => text.push_str(content),
                                pa_types::ai::UserContent::Blocks(blocks) => {
                                    for block in blocks {
                                        match block {
                                            pa_types::ai::UserContentBlock::Text(block) => {
                                                text.push_str(&block.text);
                                            }
                                            pa_types::ai::UserContentBlock::Image(_) => {
                                                text.push_str("<image>");
                                            }
                                            pa_types::ai::UserContentBlock::Raw(_)
                                            | pa_types::ai::UserContentBlock::Video(_) => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                    *seen_writer.lock().unwrap() = text;
                    let _ = (options.and_then(|options| options.api_key.clone()), model);
                    Ok(pa_ai::faux::faux_assistant_text_message(
                        "```json\n{\"action\": {\"choice\": \"left\", \"confidence\": 1.4, \
                         \"probabilities\": {\"left\": 0.75, \"right\": 0.25}}}\n```",
                        pa_ai::faux::FauxAssistantMessageOptions::default(),
                    ))
                },
            ),
        )]);
        let request = json!({ "state": { "x": 1 }, "questions": { "action": {
            "type": "choice", "instructions": "Track the target",
            "criteria": { "left": "go left", "right": "go right" }
        } }, "images": [ "data:image/png;base64,AA==" ] });
        let answer = decide(request, dir.path()).await.unwrap();
        assert_eq!(
            answer.action,
            json!({
                "choice": "left",
                "confidence": 1.0,
                "probabilities": { "left": 0.75, "right": 0.25 }
            })
        );
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains("Instructions: Track the target"), "{seen}");
        assert!(seen.contains("- left: go left"), "{seen}");
        assert!(seen.contains("- right: go right"), "{seen}");
        assert!(seen.contains("\"x\""), "{seen}");
        assert!(seen.contains("<image>"), "{seen}");
        let received = registration.received_api_keys();
        // The failure message carries nothing derived from the keys
        // (CodeQL: no key material, not even a count of it, in a log).
        let keys_reached_the_provider = received.len() >= 2
            && received
                .iter()
                .all(|key| key.as_deref() == Some("fixture-key"));
        assert!(
            keys_reached_the_provider,
            "the registry-resolved key reaches the provider on every call"
        );
    }

    /// The fixture registry recipe with the System One decision api pointing
    /// at one loopback endpoint, plus the settings reference.
    fn write_systemone_registry(dir: &Path, base: &str) -> anyhow::Result<()> {
        std::fs::write(
            dir.join("settings.json"),
            json!({ "decisionModel": "fixture-decisions/systemone-model" }).to_string(),
        )?;
        std::fs::write(
            dir.join("models.json"),
            format!(
                r#"{{ "providers": {{ "fixture-decisions": {{
                    "baseUrl": "{base}", "apiKey": "fixture-key", "api": "systemone",
                    "models": [ {{ "id": "systemone-model", "input": ["text", "image"],
                                  "cost": {{ "input": 300, "output": 600, "cacheRead": 0, "cacheWrite": 0 }} }} ]
                }} }} }}"#
            ),
        )?;
        Ok(())
    }

    /// The one-request-per-connection loopback fixture: every connection
    /// closes after one served request.
    async fn systemone_fixture(
        dir: &Path,
        reply: Value,
        seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
    ) -> anyhow::Result<String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(read, 0, "the client closed mid-request");
                    raw.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let line = line.to_ascii_lowercase();
                            line.strip_prefix("content-length:")?.trim().parse().ok()
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                };
                let request_line = head.lines().next().unwrap_or_default().split(' ');
                let path = request_line
                    .into_iter()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                seen.lock().unwrap().push((
                    path,
                    head.to_ascii_lowercase(),
                    serde_json::from_str(&body).unwrap_or(Value::Null),
                ));
                let reply = reply.to_string();
                let response = format!(
                    "HTTP/1.1 200 Status\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        write_systemone_registry(dir, &base)?;
        Ok(base)
    }

    #[test]
    fn decision_answers_parse_leniently_and_validate_the_choice() {
        let criteria = vec![
            ("left".to_string(), "go left".to_string()),
            ("right".to_string(), "go right".to_string()),
        ];
        let plain = parse_decision_answer(
            r#"{"action": {"choice": "right", "confidence": 0.5, "probabilities": {"right": 1}}}"#,
            &criteria,
        )
        .unwrap();
        assert_eq!(plain["choice"], "right");
        assert_eq!(plain["confidence"], 0.5);
        let fenced = parse_decision_answer(
            "prose\n```json\n{\"action\": {\"choice\": \"left\"}}\n```",
            &criteria,
        )
        .unwrap();
        assert_eq!(fenced["choice"], "left");
        assert!(fenced["confidence"].is_null());
        assert!(fenced["probabilities"].is_null());
        for bad in [
            "not json",
            "{}",
            "{\"action\": \"left\"}",
            "{\"action\": {\"choice\": \"up\"}}",
            "{\"action\": {\"choice\": 3}}",
        ] {
            assert!(parse_decision_answer(bad, &criteria).is_err(), "{bad}");
        }
        // Probabilities validate like the choice: a share for an
        // unrequested action, a non-number, and a number outside `0..=1`
        // all refuse instead of passing a degenerate answer through.
        for bad in [
            r#"{"action": {"choice": "right", "probabilities": {"jump": 0.5}}}"#,
            r#"{"action": {"choice": "right", "probabilities": {"right": "half"}}}"#,
            r#"{"action": {"choice": "right", "probabilities": {"right": 1.5}}}"#,
            r#"{"action": {"choice": "right", "probabilities": {"right": -0.1}}}"#,
        ] {
            assert!(parse_decision_answer(bad, &criteria).is_err(), "{bad}");
        }
    }

    /// One decision over the System One protocol, hermetic: the decision
    /// path builds the protocol request, POSTs it to the model's
    /// `/systemone` endpoint with the merged auth, and the reply envelope
    /// parses through the same answer validation.
    #[tokio::test]
    async fn decisions_serve_the_systemone_protocol_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let envelope = json!({
            "model": "fixture-decisions/systemone-model",
            // The real endpoint shape (clef's live reply): two token
            // counts, no cost, no Usage fields.
            "usage": {"input_tokens": 11, "output_tokens": 0},
            "answers": {"action": {"choice": "left", "confidence": 0.9, "probabilities": {"left": 0.9, "right": 0.1}}}
        });
        systemone_fixture(dir.path(), envelope.clone(), std::sync::Arc::clone(&seen))
            .await
            .unwrap();
        let request = json!({ "state": {"observation": 1}, "questions": { "action": {
            "type": "choice", "criteria": {"left": "go left", "right": "go right"}
        } }, "images": ["data:image/png;base64,AA=="] });
        let recorder = SemanticEdgeRecorder::open(SemanticEdgeIdentity {
            session_id: "decision-child".to_string(),
            ledger_path: None,
            parent_session_id: None,
            spawned_by_request_id: Some("parent-request".to_string()),
        });
        let resolved = resolve_decision_model(dir.path(), dir.path()).unwrap();
        let answer = serve_decision_request(request, &resolved, Some(&recorder))
            .await
            .unwrap();
        assert_eq!(answer.action["choice"], "left", "{answer:?}");
        // The endpoint's two token counts map into the typed Usage the
        // cost ledger bills (the raw shape parses as no usage, so every
        // clef decision would read as a free call), priced through the
        // resolved model.
        assert_eq!((answer.usage.input, answer.usage.output), (11, 0));
        assert!(
            (0.003..0.004).contains(&answer.usage.cost.total.as_f64()),
            "the mapped usage must carry the resolved model's cost: {answer:?}"
        );
        assert_eq!(
            answer.action["probabilities"]["left"], 0.9,
            "the per-option probabilities ride the answer: {answer:?}"
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "/systemone");
        for header in [
            "authorization: bearer fixture-key",
            "x-acp-agent-session-id: decision-child",
            "x-acp-spawned-by-request-id: parent-request",
            "x-acp-request-purpose: decision",
        ] {
            assert!(
                requests[0].1.contains(header),
                "{header}: {}",
                requests[0].1
            );
        }
        let body = &requests[0].2;
        assert_eq!(body["model"], "systemone-model");
        assert_eq!(
            body["questions"]["action"]["criteria"],
            json!({"left": "go left", "right": "go right"})
        );
        assert_eq!(
            body["images"],
            json!(["data:image/png;base64,AA=="]),
            "the images ride the protocol request"
        );
    }

    /// The envelope's `answers` run the same validation as a chat-path
    /// reply: a choice outside the requested criteria is refused, so the
    /// systemone transport cannot pass an answer through unvalidated. The
    /// refused call still spent the endpoint's tokens, so the refusal
    /// carries the mapped usage the decision child bills.
    #[tokio::test]
    async fn systemone_answers_run_the_shared_decision_validation() {
        let dir = tempfile::tempdir().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let envelope = json!({
            "model": "fixture-decisions/systemone-model",
            "usage": {"input_tokens": 11, "output_tokens": 3},
            "answers": {"action": {"choice": "up"}}
        });
        systemone_fixture(dir.path(), envelope, std::sync::Arc::clone(&seen))
            .await
            .unwrap();
        let request = json!({ "state": {}, "questions": { "action": {
            "type": "choice", "criteria": {"left": "go left", "right": "go right"}
        } } });
        let error = decide(request, dir.path()).await.unwrap_err();
        assert!(
            error.to_string().contains("chose"),
            "the envelope's choice must be validated against the criteria: {error}"
        );
        let refused = error
            .downcast_ref::<RefusedDecisionReply>()
            .expect("a refused answer carries the call's usage");
        assert_eq!((refused.usage.input, refused.usage.output), (11, 3));
    }
}
