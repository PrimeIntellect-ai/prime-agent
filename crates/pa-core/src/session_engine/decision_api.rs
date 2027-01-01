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
) -> anyhow::Result<ServedDecision> {
    // One wall-clock budget for the whole call: the auth resolution and
    // the completion share this deadline, so a slow credential phase
    // leaves the completion only what remains.
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(DECISION_TIMEOUT_MS);
    // This call's credential, resolved at request time: the model
    // selection stays cached for the engine's lifetime, the auth does
    // not.
    let auth = resolved.resolve_request_auth(deadline).await?;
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
/// expired credential never replays the engine-start key.
///
/// # Errors
///
/// Returns the request or provider failure as an actionable message.
pub async fn serve_decision_request(
    request: Value,
    resolved: &ResolvedDecisionModel,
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
    serve_decision(resolved, &request).await
}

#[cfg(test)]
mod tests;
