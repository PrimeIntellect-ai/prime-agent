//! Amazon Bedrock Converse Stream provider. Raw-HTTP implementation of the TS `amazon-bedrock.ts`:
//! SigV4-signed `POST /model/{modelId}/converse-stream`, binary eventstream decoding, message
//! conversion and cache points, credential/region resolution; bearer-token auth, `SigV4` skip for
//! local gateways, GovCloud-safe request fields.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{json, Value};

mod auth;
mod convert;
mod credential_process;
mod events;
mod eventstream;
mod goaway;
mod h2;

use crate::env_api_keys::get_env_api_key;
use crate::event_stream::{
    create_assistant_message_event_stream, AssistantMessageEvent, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::providers::bedrock::auth::{resolve_credentials, resolve_endpoint, sigv4_headers};
use crate::providers::bedrock::convert::{
    convert_messages, convert_tool_config, get_model_match_candidates, map_stop_reason,
    map_thinking_level_to_effort, supports_always_on_adaptive_thinking, BedrockToolChoice,
};
pub(crate) use crate::providers::bedrock::convert::{
    is_anthropic_claude_model, supports_adaptive_thinking,
};
use crate::providers::bedrock::events::{handle_event, BedrockStreamState};
use crate::providers::bedrock::eventstream::EventStreamDecoder;
use crate::providers::simple_options::{build_base_options, clamp_reasoning};
use crate::registry::Provider;
use crate::types::{
    done_reason, error_reason, AssistantMessage, CacheRetention, Context, Model,
    ModelThinkingLevel, SimpleStreamOptions, StopReason, StreamOptions, ThinkingBudgets, Usage,
};
use crate::utils_inner::diagnostics::now_ms;
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::stream_failure::{
    record_stream_failure, stream_failure_from_stop_reason, ConnectionErrorProfile, ProviderError,
    ProviderHttpError,
};

pub const API_BEDROCK_CONVERSE_STREAM: &str = "bedrock-converse-stream";

/// How Claude's thinking content is returned (`thinkingDisplay` in the TS).
#[allow(dead_code)] // full TS option surface; variants set by callers
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BedrockThinkingDisplay {
    Summarized,
    Omitted,
}

impl BedrockThinkingDisplay {
    fn as_str(self) -> &'static str {
        match self {
            BedrockThinkingDisplay::Summarized => "summarized",
            BedrockThinkingDisplay::Omitted => "omitted",
        }
    }
}

/// Provider-specific request options.
#[derive(Clone, Default)]
pub struct BedrockOptions {
    pub base: StreamOptions,
    pub region: Option<String>,
    pub profile: Option<String>,
    pub tool_choice: Option<BedrockToolChoice>,
    pub reasoning: Option<ModelThinkingLevel>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub interleaved_thinking: Option<bool>,
    pub thinking_display: Option<BedrockThinkingDisplay>,
    /// Ordered (`BTreeMap`): the metadata serializes into the request body (`requestMetadata`), and
    /// unordered iteration would leak random key order into the cacheable prefix.
    pub request_metadata: Option<std::collections::BTreeMap<String, String>>,
    pub bearer_token: Option<String>,
}

impl BedrockOptions {
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            ..Default::default()
        }
    }
}

/// Human-readable prefixes for Bedrock SDK exception names: the downstream retry logic matches
/// patterns like `server.?error`, so the legacy prefix format is preserved.
const BEDROCK_ERROR_PREFIXES: [(&str, &str); 5] = [
    ("InternalServerException", "Internal server error"),
    ("ModelStreamErrorException", "Model stream error"),
    ("ValidationException", "Validation error"),
    ("ThrottlingException", "Throttling error"),
    ("ServiceUnavailableException", "Service unavailable"),
];

pub(crate) fn bedrock_error_prefix(exception_name: &str) -> String {
    for (name, prefix) in BEDROCK_ERROR_PREFIXES {
        if name == exception_name {
            return prefix.to_string();
        }
    }
    exception_name.to_string()
}

/// `formatBedrockError`'s composed form for an AWS SDK exception: `{prefix}: {message}` with the
/// human-readable prefix for known exception names (`prefix` falls back to the raw SDK exception
/// name).
pub(crate) fn bedrock_exception_message(exception_name: &str, message: &str) -> String {
    format!("{}: {}", bedrock_error_prefix(exception_name), message)
}

/// The endpoint's connection port (explicit, else the scheme default).
fn bedrock_endpoint_port(endpoint: &str) -> u16 {
    url::Url::parse(endpoint)
        .ok()
        .and_then(|url| url.port())
        .unwrap_or(443)
}

/// The AWS SDK error deserialization for a non-2xx response: the error name comes from the body
/// `__type`/`code`, the message from the body `message` (defaulting to "`UnknownError`"); unknown
/// names fall through `parsedBody.code || errorCode || statusCode`.
fn bedrock_http_error(
    status: u16,
    body: &str,
    headers: &std::collections::HashMap<String, String>,
) -> ProviderError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let body_code = parsed
        .as_ref()
        .and_then(|parsed| {
            let code = parsed
                .get("code")
                .or_else(|| parsed.get("Code"))
                .and_then(serde_json::Value::as_str);
            let typed = parsed
                .get("__type")
                .or_else(|| parsed.get("errorType"))
                .and_then(serde_json::Value::as_str);
            code.or(typed)
        })
        .map(|raw| raw.rsplit('#').next().unwrap_or(raw).to_string());
    let header_code = headers
        .get("x-amzn-errortype")
        .map(|value| value.split(':').next().unwrap_or(value).to_string());
    // The generic fallback names the error by the raw status code text.
    let exception_name = body_code
        .or(header_code)
        .unwrap_or_else(|| status.to_string());
    let message = parsed
        .as_ref()
        .and_then(|parsed| parsed.get("message").or_else(|| parsed.get("Message")))
        .and_then(serde_json::Value::as_str)
        // `decorateServiceException`: `message || Message || "UnknownError"`
        .map_or_else(|| "UnknownError".to_string(), str::to_string);
    ProviderError::Http(ProviderHttpError {
        message: bedrock_exception_message(&exception_name, &message),
        // AWS SDK exceptions carry no `.status` field for the TS classifier
        // (`$metadata.httpStatusCode` is not read).
        status: None,
        body: None,
        headers: HashMap::default(),
        request_id: None,
        sdk_name: Some(exception_name),
        retry_after_ms: None,
        provider_error_type: None,
    })
}

/// The opened bedrock response, whichever transport produced it: the reqwest path (http1 handler,
/// https ALPN) or the direct h2c path.
enum BedrockResponse {
    Http(HttpResponse),
    H2(crate::providers::bedrock::h2::H2Response),
}

impl BedrockResponse {
    fn status(&self) -> u16 {
        match self {
            BedrockResponse::Http(response) => response.status,
            BedrockResponse::H2(response) => response.status,
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            BedrockResponse::Http(response) => response.headers.get(name).cloned(),
            BedrockResponse::H2(response) => response.headers.get(name).cloned(),
        }
    }

    fn headers(&self) -> std::collections::HashMap<String, String> {
        match self {
            BedrockResponse::Http(response) => response.headers.clone(),
            BedrockResponse::H2(response) => response.headers.clone(),
        }
    }

    async fn next_bytes(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        match self {
            BedrockResponse::Http(response) => response.next_bytes().await,
            BedrockResponse::H2(response) => response.next_bytes().await,
        }
    }

    async fn read_all_text(&mut self) -> Result<String, ProviderError> {
        match self {
            BedrockResponse::Http(response) => response.read_all_text().await,
            BedrockResponse::H2(response) => response.read_all_text().await,
        }
    }
}

/// The TS `AWS_BEDROCK_FORCE_HTTP1` request-handler switch.
fn bedrock_force_http1() -> bool {
    std::env::var("AWS_BEDROCK_FORCE_HTTP1").as_deref() == Ok("1")
}

/// The TS proxy-env request-handler switch: any configured proxy environment variable selects the
/// http1 handler (reqwest honors the proxy environment natively).
fn bedrock_proxy_configured() -> bool {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ]
    .iter()
    .any(|key| std::env::var(key).is_ok_and(|value| !value.is_empty()))
}

pub fn stream_bedrock(
    model: &Model,
    context: &Context,
    options: Option<&BedrockOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: API_BEDROCK_CONVERSE_STREAM.to_string(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: now_ms(),
            rest: Map::default(),
        };

        let result = run_stream(
            &model,
            &context,
            options.as_ref(),
            &mut output,
            &writer,
            None,
        )
        .await;
        match result {
            Ok(()) => {
                writer.push(AssistantMessageEvent::Done {
                    reason: done_reason(output.stop_reason),
                    message: output,
                });
                writer.end(None);
            }
            Err(error) => {
                output.stop_reason = if error == ProviderError::Aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                // TS surfaces `formatBedrockError(error)`: the SDK exception name prefix form, not
                // the classified stream-failure rewrite.
                output.error_message = Some(error.to_string());
                record_stream_failure(
                    (&model.provider, &model.id, &model.api),
                    &mut output,
                    &error,
                );
                writer.push(AssistantMessageEvent::Error {
                    reason: error_reason(output.stop_reason),
                    error: output.clone(),
                });
                writer.end(Some(output));
            }
        }
    });

    reader
}

fn resolve_cache_retention(cache_retention: Option<CacheRetention>) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

fn is_gov_cloud_bedrock_target(model: &Model, options: &BedrockOptions) -> bool {
    if options
        .region
        .as_deref()
        .is_some_and(|region| region.to_lowercase().starts_with("us-gov-"))
    {
        return true;
    }
    let model_id = model.id.to_lowercase();
    model_id.starts_with("us-gov.") || model_id.starts_with("arn:aws-us-gov:")
}

fn build_additional_model_request_fields(
    model: &Model,
    options: &BedrockOptions,
) -> Result<Option<Value>, String> {
    let Some(reasoning) = options.reasoning else {
        return Ok(None);
    };
    if !model.reasoning {
        return Ok(None);
    }

    if reasoning == ModelThinkingLevel::Off {
        // Haiku 5.x thinks by default when the request carries no `thinking` field, so "off" has to
        // say so explicitly, as the Anthropic route does.
        let thinks_by_default = is_anthropic_claude_model(model)
            && get_model_match_candidates(&model.id, Some(&model.name))
                .iter()
                .any(|candidate| candidate.contains("haiku-5"));
        return Ok(thinks_by_default.then(|| json!({ "thinking": { "type": "disabled" } })));
    }

    if is_anthropic_claude_model(model) {
        // GovCloud Bedrock currently rejects the Claude thinking.display field. Omit it there until
        // the GovCloud Converse schema catches up.
        let display = if is_gov_cloud_bedrock_target(model, options) {
            None
        } else {
            Some(
                options
                    .thinking_display
                    .unwrap_or(BedrockThinkingDisplay::Summarized)
                    .as_str(),
            )
        };
        let mut result = if supports_adaptive_thinking(&model.id, Some(&model.name)) {
            let mut thinking = Map::new();
            thinking.insert("type".into(), json!("adaptive"));
            if let Some(display) = display {
                thinking.insert("display".into(), json!(display));
            }
            let effort = map_thinking_level_to_effort(model, reasoning)?;
            json!({
                "thinking": Value::Object(thinking),
                "output_config": {
                    "effort": effort,
                }
            })
        } else {
            const DEFAULT_BUDGETS: [(ModelThinkingLevel, u64); 6] = [
                (ModelThinkingLevel::Minimal, 1024),
                (ModelThinkingLevel::Low, 2048),
                (ModelThinkingLevel::Medium, 8192),
                (ModelThinkingLevel::High, 16384),
                // Budget-based Claude has no xhigh tier, clamp to high
                (ModelThinkingLevel::Xhigh, 16384),
                // Budget-based Claude has no max tier, clamp to high
                (ModelThinkingLevel::Max, 16384),
            ];
            // Custom budgets are keyed by the clamped level; xhigh/max resolve through the `high`
            // entry, matching the TS.
            let clamped_level = clamp_reasoning(reasoning);
            let custom_budget =
                options
                    .thinking_budgets
                    .as_ref()
                    .and_then(|budgets| match clamped_level {
                        ModelThinkingLevel::Minimal => budgets.minimal,
                        ModelThinkingLevel::Low => budgets.low,
                        ModelThinkingLevel::Medium => budgets.medium,
                        _ => budgets.high,
                    });
            let budget = custom_budget.or_else(|| {
                DEFAULT_BUDGETS
                    .iter()
                    .find(|(level, _)| *level == reasoning)
                    .map(|(_, budget)| *budget)
            });
            let mut thinking = Map::new();
            thinking.insert("type".into(), json!("enabled"));
            thinking.insert("budget_tokens".into(), json!(budget));
            if let Some(display) = display {
                thinking.insert("display".into(), json!(display));
            }
            json!({ "thinking": Value::Object(thinking) })
        };

        if !supports_adaptive_thinking(&model.id, Some(&model.name))
            && options.interleaved_thinking.unwrap_or(true)
        {
            result["anthropic_beta"] = json!(["interleaved-thinking-2025-05-14"]);
        }

        return Ok(Some(result));
    }

    Ok(None)
}

use serde_json::Map;

/// Percent-encode the model id for the `/model/{modelId}/converse-stream` path, matching the SDK's
/// URI-component encoding of path labels.
fn encode_model_id(model_id: &str) -> String {
    let mut encoded = String::new();
    for byte in model_id.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            encoded.push(c);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Headers the Bedrock transport owns: caller/stream-option headers never override them — the
/// `SigV4`/bearer credentials, the `SigV4` bookkeeping headers, and the fixed JSON body types.
const BEDROCK_TRANSPORT_OWNED_HEADERS: [&str; 6] = [
    "authorization",
    "host",
    "x-amz-date",
    "x-amz-security-token",
    "content-type",
    "accept",
];

/// The caller/stream-option headers (the injected session identity among them) that travel on
/// the Bedrock request. They join the signed header set on the `SigV4` path: AWS expects every
/// sent header to be signed.
///
/// Case-variant duplicates (an `X-PI-Session-Id` beside an `x-pi-session-id`) collapse to one
/// canonical entry — a duplicated name in the signed set changes AWS's canonical request and the
/// signature stops matching. The source is a `HashMap` whose iteration order is random, so
/// "first wins" would be nondeterministic: the entry with the lexicographically smallest value
/// wins instead, giving duplicate callers one stable canonical entry. Output sorts by name, so
/// the merged set feeds the wire and the signed headers in a stable order.
fn bedrock_caller_headers(options: &BedrockOptions) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = options
        .base
        .headers
        .iter()
        .flatten()
        .filter(|(name, _)| {
            !BEDROCK_TRANSPORT_OWNED_HEADERS
                .iter()
                .any(|owned| name.eq_ignore_ascii_case(owned))
        })
        .map(|(name, value)| (name.to_lowercase(), value.clone()))
        .collect();
    headers.sort();
    headers.dedup_by(|(name, _), (next_name, _)| name == next_name);
    headers
}

/// The extra header set the Bedrock request carries beside its fixed content types: the
/// request-metadata mirror plus the caller headers, deduped case-insensitively to a single entry
/// per name. The metadata mirror wins over a caller-supplied copy — it must match the
/// `requestMetadata` the body carries.
fn bedrock_extra_signed_headers(options: &BedrockOptions) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(metadata) = &options.request_metadata {
        headers.push((
            "x-amzn-bedrock-request-metadata".into(),
            serde_json::to_string(metadata).unwrap_or_default(),
        ));
    }
    headers.extend(bedrock_caller_headers(options));
    let mut seen = std::collections::HashSet::new();
    headers.retain(|(name, _)| seen.insert(name.clone()));
    headers
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
/// `transport_override` pins the wire transport for the converse-stream wire tests, whose mock
/// speaks h2c only: the environment-derived selection (`AWS_BEDROCK_FORCE_HTTP1`, proxy
/// variables) must not flip them onto the http1 handler. `None` derives the transport from the
/// endpoint scheme and the environment, mirroring the TS request-handler switch.
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&BedrockOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
    transport_override: Option<crate::providers::bedrock::h2::BedrockTransport>,
) -> Result<(), ProviderError> {
    let options = options.cloned().unwrap_or_default();
    let _ = get_env_api_key(&model.provider); // Bedrock auth never uses provider env keys

    if options
        .base
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let cache_retention = resolve_cache_retention(options.base.cache_retention);

    let mut inference_config = Map::new();
    if let Some(max_tokens) = options.base.max_tokens {
        inference_config.insert("maxTokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = options.base.temperature {
        if !supports_always_on_adaptive_thinking(&model.id, Some(&model.name)) {
            inference_config.insert("temperature".into(), json!(temperature));
        }
    }

    let mut command_input = Map::new();
    command_input.insert("modelId".into(), json!(model.id));
    command_input.insert(
        "messages".into(),
        json!(convert_messages(context, model, cache_retention)),
    );
    if let Some(system) =
        build_system_prompt_blocks(context.system_prompt.as_deref(), model, cache_retention)
    {
        command_input.insert("system".into(), json!(system));
    }
    if !inference_config.is_empty() {
        command_input.insert("inferenceConfig".into(), Value::Object(inference_config));
    }
    if let Some(tool_config) =
        convert_tool_config(context.tools.as_deref(), options.tool_choice.as_ref())
    {
        command_input.insert("toolConfig".into(), tool_config);
    }
    if let Some(fields) =
        build_additional_model_request_fields(model, &options).map_err(ProviderError::Message)?
    {
        command_input.insert("additionalModelRequestFields".into(), fields);
    }
    if let Some(metadata) = &options.request_metadata {
        command_input.insert("requestMetadata".into(), json!(metadata));
    }

    let mut payload = Value::Object(command_input);
    if let Some(on_payload) = &options.base.on_payload {
        if let Some(next) = on_payload(payload.clone(), model) {
            payload = next;
        }
    }

    let (endpoint, region) = resolve_endpoint(model, &options);
    let path = format!("/model/{}/converse-stream", encode_model_id(&model.id));
    let host = url::Url::parse(&endpoint)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .ok_or_else(|| ProviderError::Message(format!("Invalid Bedrock endpoint: {endpoint}")))?;
    let url = format!("{endpoint}{path}");

    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "application/json".into()),
    ];
    if let Some((name, value)) = model.headers.iter().flatten().next() {
        let _ = (name, value);
    }

    // requestMetadata also travels as the X-Amzn-Bedrock-Request-Metadata header, and the
    // caller headers ride along with it: without this merge, a session-scoped Bedrock request
    // would never carry its session identity. On the SigV4 path the whole set is signed; on the
    // bearer path it passes through unsigned.
    let extra_signed_headers = bedrock_extra_signed_headers(&options);

    // Bearer-token auth bypasses SigV4 entirely.
    let bearer_token = options
        .bearer_token
        .clone()
        .or_else(|| std::env::var("AWS_BEARER_TOKEN_BEDROCK").ok())
        .filter(|token| !token.is_empty());
    let use_bearer =
        bearer_token.is_some() && std::env::var("AWS_BEDROCK_SKIP_AUTH").as_deref() != Ok("1");

    if use_bearer {
        headers.push((
            "authorization".into(),
            format!("Bearer {}", bearer_token.expect("checked above")),
        ));
        for (name, value) in &extra_signed_headers {
            headers.push((name.clone(), value.clone()));
        }
    } else {
        // Resolution may run the profile's credential_process, so it honours the request's signal;
        // leaving the select drops the resolution, which kills a stalled process.
        let cancelled = async {
            match &options.base.signal {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let credentials = tokio::select! {
            () = cancelled => return Err(ProviderError::Aborted),
            credentials = resolve_credentials(options.profile.as_deref()) => credentials,
        }
        .ok_or_else(|| {
            ProviderError::Message("No AWS credentials available for Bedrock".to_string())
        })?;
        let (amz_date, authorization, security_token) = sigv4_headers(
            &crate::providers::bedrock::auth::SigV4Params {
                method: "POST",
                path: &path,
                host: &host,
                region: &region,
                service: "bedrock",
                body: payload.to_string().as_bytes(),
                extra_signed_headers: &extra_signed_headers,
            },
            &credentials,
        );
        headers.push(("x-amz-date".into(), amz_date));
        headers.push(("authorization".into(), authorization));
        if let Some(security_token) = security_token {
            headers.push(("x-amz-security-token".into(), security_token));
        }
        for (name, value) in &extra_signed_headers {
            headers.push((name.clone(), value.clone()));
        }
    }

    // The TS request-handler selection: http2 by default, http1 for AWS_BEDROCK_FORCE_HTTP1 or a
    // proxy environment. Cleartext endpoints speak h2c prior-knowledge HTTP/2 directly; https
    // endpoints negotiate h2 via TLS ALPN through reqwest.
    let scheme = url::Url::parse(&url)
        .map(|parsed| parsed.scheme().to_string())
        .unwrap_or_default();
    let endpoint_port = bedrock_endpoint_port(&url);
    let transport = transport_override.unwrap_or_else(|| {
        crate::providers::bedrock::h2::select_transport(
            &scheme,
            bedrock_force_http1(),
            bedrock_proxy_configured(),
        )
    });
    let mut response: BedrockResponse = match transport {
        crate::providers::bedrock::h2::BedrockTransport::Http1Handler => BedrockResponse::Http(
            send(RequestOptions {
                method: reqwest::Method::POST,
                url,
                headers,
                body: Some(payload.to_string()),
                signal: options.base.signal.clone(),
                timeout_ms: options.base.timeout_ms,
                connection: ConnectionErrorProfile::AwsHttp1 {
                    host: host.clone(),
                    port: endpoint_port,
                },
                transport: crate::utils_inner::http::Transport::Http1,
            })
            .await?,
        ),
        crate::providers::bedrock::h2::BedrockTransport::H2TlsAlpn => BedrockResponse::Http(
            send(RequestOptions {
                method: reqwest::Method::POST,
                url,
                headers,
                body: Some(payload.to_string()),
                signal: options.base.signal.clone(),
                timeout_ms: options.base.timeout_ms,
                connection: ConnectionErrorProfile::AwsHttp2 {
                    host: host.clone(),
                    port: endpoint_port,
                },
                transport: crate::utils_inner::http::Transport::H2Alpn,
            })
            .await?,
        ),
        crate::providers::bedrock::h2::BedrockTransport::H2Cleartext => BedrockResponse::H2(
            crate::providers::bedrock::h2::send_h2(
                crate::providers::bedrock::h2::H2RequestOptions {
                    url,
                    headers,
                    body: payload.to_string().into_bytes(),
                    signal: options.base.signal.clone(),
                    timeout_ms: options.base.timeout_ms,
                    connection: ConnectionErrorProfile::AwsHttp2 {
                        host: host.clone(),
                        port: endpoint_port,
                    },
                },
            )
            .await?,
        ),
    };

    if let Some(on_response) = &options.base.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status(),
                // Collected into the ordered map: the hook payload can serialize, and the HTTP
                // header arrival order is not a stable serialization order.
                headers: response.headers().into_iter().collect(),
            },
            model,
        );
    }

    if response.status() >= 400 {
        let body = response.read_all_text().await.unwrap_or_default();
        let status = response.status();
        let headers = response.headers();
        return Err(bedrock_http_error(status, &body, &headers));
    }

    let request_id = response
        .header("x-amzn-requestid")
        .or_else(|| response.header("x-amzn-request-id"));

    let mut state = BedrockStreamState::new();
    // The TS try/catch encloses this whole streaming section, including the abort and stop-reason
    // checks; the catch settles partial tool calls before the error event carries the message.
    let stream_result: Result<(), ProviderError> = async {
        let mut decoder = EventStreamDecoder::new();
        let mut stream_error: Option<ProviderError> = None;
        loop {
            let Some(chunk) = response.next_bytes().await? else {
                break;
            };
            // A checksum failure is a hard stream error: silently skipping the frame would let a
            // later clean HTTP EOF report success with the dropped event's usage missing
            // (#4456). Frames decoded before the corrupt one are valid, so they are handled
            // first and the partial reply is settled before the error fails the request.
            let (messages, decode_error) = decoder.push(&chunk);
            for message in messages {
                match handle_event(
                    &message,
                    model,
                    output,
                    writer,
                    &mut state,
                    request_id.as_ref(),
                ) {
                    Ok(()) => {}
                    Err(error) => {
                        stream_error = Some(error);
                        break;
                    }
                }
            }
            if stream_error.is_some() {
                break;
            }
            if let Some(error) = decode_error {
                return Err(ProviderError::Message(error.message().to_string()));
            }
        }
        if let Some(error) = stream_error {
            return Err(error);
        }
        if let Some(error) = decoder.finish() {
            return Err(ProviderError::Message(error.message().to_string()));
        }

        if options
            .base
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        if matches!(output.stop_reason, StopReason::Aborted | StopReason::Error) {
            return Err(ProviderError::StreamFailure(
                stream_failure_from_stop_reason(
                    output.stop_reason_raw.as_deref(),
                    request_id.as_deref(),
                ),
            ));
        }

        Ok(())
    }
    .await;

    if let Err(error) = stream_result {
        state.settle_partial_tool_calls(output);
        return Err(error);
    }

    Ok(())
}

use crate::providers::bedrock::convert::build_system_prompt as build_system_prompt_blocks;

pub fn stream_simple_bedrock(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let base = build_base_options(model, options, None);
    let reasoning = options.and_then(|options| options.reasoning);
    let thinking_budgets = options.and_then(|options| options.thinking_budgets.clone());

    if reasoning.is_none() || reasoning == Some(ModelThinkingLevel::Off) {
        return stream_bedrock(
            model,
            context,
            Some(&BedrockOptions {
                base,
                reasoning: Some(ModelThinkingLevel::Off),
                ..Default::default()
            }),
        );
    }

    if is_anthropic_claude_model(model) {
        if supports_adaptive_thinking(&model.id, Some(&model.name)) {
            return stream_bedrock(
                model,
                context,
                Some(&BedrockOptions {
                    base,
                    reasoning,
                    thinking_budgets,
                    ..Default::default()
                }),
            );
        }

        let ceiling = crate::stream::thinking_max_tokens_ceiling(model, context);
        let adjusted = match crate::providers::simple_options::adjust_max_tokens_for_thinking(
            base.max_tokens.unwrap_or(0),
            ceiling,
            reasoning.expect("checked above"),
            thinking_budgets.as_ref(),
        ) {
            Ok(adjusted) => adjusted,
            Err(message) => {
                let (writer, reader) = create_assistant_message_event_stream();
                let message = AssistantMessage {
                    content: Vec::new(),
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Error,
                    stop_reason_raw: None,
                    error_message: Some(message),
                    timestamp: now_ms(),
                    rest: Map::default(),
                };
                writer.push(AssistantMessageEvent::Error {
                    reason: error_reason(StopReason::Error),
                    error: message.clone(),
                });
                writer.end(Some(message));
                return reader;
            }
        };

        let clamped_level = clamp_reasoning(reasoning.expect("checked above"));
        let mut budgets = thinking_budgets.unwrap_or_default();
        match clamped_level {
            ModelThinkingLevel::Minimal => budgets.minimal = Some(adjusted.1),
            ModelThinkingLevel::Low => budgets.low = Some(adjusted.1),
            ModelThinkingLevel::Medium => budgets.medium = Some(adjusted.1),
            _ => budgets.high = Some(adjusted.1),
        }

        return stream_bedrock(
            model,
            context,
            Some(&BedrockOptions {
                base: StreamOptions {
                    max_tokens: Some(adjusted.0),
                    ..base
                },
                reasoning,
                thinking_budgets: Some(budgets),
                ..Default::default()
            }),
        );
    }

    stream_bedrock(
        model,
        context,
        Some(&BedrockOptions {
            base,
            reasoning,
            thinking_budgets,
            ..Default::default()
        }),
    )
}

/// Registry provider for the `bedrock-converse-stream` API.
pub struct BedrockConverseStreamProvider;

impl Provider for BedrockConverseStreamProvider {
    fn api(&self) -> &str {
        API_BEDROCK_CONVERSE_STREAM
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| BedrockOptions::from_base(base.clone()));
        stream_bedrock(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_bedrock(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::bedrock::auth::{
        get_standard_bedrock_endpoint_region, should_use_explicit_bedrock_endpoint, AwsCredentials,
        SigV4Params,
    };

    /// Throttling exceptions keep their name as the classification key ("throttl" -> `rate_limit`),
    /// like the TS rethrown stream exception.
    #[test]
    fn bedrock_throttling_error_classifies() {
        let error = bedrock_http_error(
            429,
            "{\"__type\":\"ThrottlingException\",\"message\":\"too many\"}",
            &HashMap::default(),
        );
        let info = crate::utils_inner::stream_failure::extract_stream_failure_info(&error);
        assert_eq!(
            info.kind,
            crate::utils_inner::stream_failure::StreamFailureKind::RateLimit
        );
    }

    #[test]
    fn parses_standard_endpoint_regions() {
        assert_eq!(
            get_standard_bedrock_endpoint_region("https://bedrock-runtime.us-west-2.amazonaws.com"),
            Some("us-west-2".to_string())
        );
        assert_eq!(
            get_standard_bedrock_endpoint_region(
                "https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com"
            ),
            Some("us-gov-west-1".to_string())
        );
        assert_eq!(
            get_standard_bedrock_endpoint_region("https://example.com"),
            None
        );
    }

    #[test]
    fn explicit_endpoint_rules() {
        assert!(should_use_explicit_bedrock_endpoint(
            "http://localhost:8000",
            None,
            false
        ));
        assert!(!should_use_explicit_bedrock_endpoint(
            "https://bedrock-runtime.us-west-2.amazonaws.com",
            Some("us-west-2"),
            false
        ));
    }

    #[test]
    fn normalizes_tool_call_ids() {
        use crate::providers::bedrock::convert::normalize_tool_call_id;
        assert_eq!(normalize_tool_call_id("toolu_01ABCdef"), "toolu_01ABCdef");
        assert_eq!(normalize_tool_call_id(&"a".repeat(80)).len(), 64);
    }

    /// Caller headers (the injected session identity among them) travel on the Bedrock request;
    /// transport-owned headers (credentials, `SigV4` bookkeeping, the fixed JSON body types) never
    /// come from options.
    #[test]
    fn caller_headers_travel_but_transport_owned_headers_do_not() {
        let options = BedrockOptions::from_base(StreamOptions {
            session_id: Some("conversation".into()),
            headers: Some(HashMap::from([
                ("X-PI-Session-Id".to_string(), "conversation".to_string()),
                ("x-custom-gateway".to_string(), "value".to_string()),
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("authorization".to_string(), "Bearer nope".to_string()),
                ("x-amz-date".to_string(), "2030-01-01".to_string()),
            ])),
            ..Default::default()
        });
        assert_eq!(
            bedrock_caller_headers(&options),
            vec![
                ("x-custom-gateway".to_string(), "value".to_string()),
                ("x-pi-session-id".to_string(), "conversation".to_string()),
            ]
        );
        assert_eq!(
            bedrock_caller_headers(&BedrockOptions::default()),
            Vec::new()
        );
    }

    /// Case-variant duplicates in the caller headers collapse to one canonical entry: a
    /// duplicated name in the signed set changes AWS's canonical request, and the signature
    /// stops matching. The `HashMap` iteration order is random, so the lexicographically
    /// smallest value wins — a stable, documented pick rather than a random first entry.
    #[test]
    fn case_variant_caller_headers_collapse_to_one_canonical_entry() {
        let options = BedrockOptions::from_base(StreamOptions {
            headers: Some(HashMap::from([
                ("X-Custom-Gateway".to_string(), "b".to_string()),
                ("x-custom-gateway".to_string(), "a".to_string()),
                ("x-pi-session-id".to_string(), "conversation".to_string()),
            ])),
            ..Default::default()
        });
        assert_eq!(
            bedrock_caller_headers(&options),
            vec![
                ("x-custom-gateway".to_string(), "a".to_string()),
                ("x-pi-session-id".to_string(), "conversation".to_string()),
            ]
        );
    }

    /// The merged extra signed set carries one entry per name: the request-metadata mirror beats
    /// a caller-supplied copy of the same header (the mirror must match the body's
    /// `requestMetadata`), and duplicated caller entries do not reach the signed set.
    #[test]
    fn merged_signed_headers_dedupe_the_metadata_overlap_and_caller_duplicates() {
        let options = BedrockOptions {
            base: StreamOptions {
                headers: Some(HashMap::from([
                    (
                        "X-Amzn-Bedrock-Request-Metadata".to_string(),
                        r#"{"caller": "copy"}"#.to_string(),
                    ),
                    ("X-Pi-Session-Id".to_string(), "conversation".to_string()),
                ])),
                ..Default::default()
            },
            request_metadata: Some(std::collections::BTreeMap::from([(
                "team".to_string(),
                "a".to_string(),
            )])),
            ..Default::default()
        };
        assert_eq!(
            bedrock_extra_signed_headers(&options),
            vec![
                (
                    "x-amzn-bedrock-request-metadata".to_string(),
                    r#"{"team":"a"}"#.to_string(),
                ),
                ("x-pi-session-id".to_string(), "conversation".to_string()),
            ]
        );
    }

    /// Signing the merged set puts every name in `SignedHeaders` exactly once — the duplicate
    /// rejection AWS would otherwise answer with starts upstream of the signer.
    #[test]
    fn signing_the_merged_set_keeps_signed_headers_canonical() {
        let options = BedrockOptions::from_base(StreamOptions {
            session_id: Some("conversation".into()),
            headers: Some(HashMap::from([
                ("X-Pi-Session-Id".to_string(), "conversation".to_string()),
                ("x-pi-session-id".to_string(), "other".to_string()),
            ])),
            ..Default::default()
        });
        let merged = bedrock_extra_signed_headers(&options);
        assert_eq!(
            merged,
            vec![("x-pi-session-id".to_string(), "conversation".to_string())]
        );
        let (amz_date, authorization, _) = sigv4_headers(
            &SigV4Params {
                method: "POST",
                path: "/model/m/converse-stream",
                host: "example.com",
                region: "us-east-1",
                service: "bedrock",
                body: b"{}",
                extra_signed_headers: &merged,
            },
            &AwsCredentials {
                access_key_id: "AKIDEXAMPLE".to_string(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
                session_token: None,
            },
        );
        let signed_headers = authorization
            .split("SignedHeaders=")
            .nth(1)
            .and_then(|rest| rest.split(", Signature").next())
            .unwrap_or_default();
        assert!(!amz_date.is_empty());
        assert_eq!(
            signed_headers,
            "content-type;host;x-amz-date;x-pi-session-id"
        );
    }

    #[test]
    fn gov_cloud_detection() {
        let model = test_model("arn:aws-us-gov:bedrock:us-gov-west-1::foundation-model/test");
        let options = BedrockOptions::default();
        assert!(is_gov_cloud_bedrock_target(&model, &options));

        let options = BedrockOptions {
            region: Some("us-gov-east-1".into()),
            ..Default::default()
        };
        assert!(is_gov_cloud_bedrock_target(
            &test_model("us.anthropic.claude"),
            &options
        ));
    }

    /// Haiku 5.x thinks by default, so thinking off must send `thinking: {type: "disabled"}` on
    /// Bedrock, as the Anthropic route does. Haiku 4.5 does not think unasked and gets no field.
    #[tokio::test]
    async fn thinking_off_disables_haiku_5_default_thinking() {
        for (id, name, expected) in [
            (
                "us.anthropic.claude-haiku-5-5-v1",
                "Claude Haiku 5.5",
                json!({ "thinking": { "type": "disabled" } }),
            ),
            (
                "us.anthropic.claude-haiku-4-5-v1",
                "Claude Haiku 4.5",
                Value::Null,
            ),
        ] {
            let model = Model {
                name: name.into(),
                // A closed local port: the payload hook below cancels the request before it sends.
                base_url: "http://127.0.0.1:9".into(),
                ..test_model(id)
            };
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
            let signal = tokio_util::sync::CancellationToken::new();
            let options = SimpleStreamOptions {
                base: StreamOptions {
                    signal: Some(signal.clone()),
                    on_payload: Some(std::sync::Arc::new({
                        let captured = std::sync::Arc::clone(&captured);
                        move |payload: Value, _model: &Model| {
                            *captured.lock().unwrap() = Some(payload);
                            signal.cancel();
                            None
                        }
                    })),
                    ..Default::default()
                },
                reasoning: Some(ModelThinkingLevel::Off),
                thinking_budgets: None,
            };
            let context = Context {
                system_prompt: None,
                messages: Vec::new(),
                tools: None,
            };
            stream_simple_bedrock(&model, &context, Some(&options))
                .collect()
                .await;
            let payload = captured.lock().unwrap().take().expect("payload captured");
            assert_eq!(payload["additionalModelRequestFields"], expected, "{id}");
        }
    }

    #[tokio::test]
    async fn thinking_budget_folding_clamps_to_available_context_window() {
        let model = Model {
            base_url: "http://127.0.0.1:9".into(),
            context_window: 20_000,
            max_tokens: 65_536,
            ..test_model("anthropic.claude-sonnet-4-5-20250929-v1:0")
        };
        // ~10_000 estimated input tokens -> 10_000 room left in a 20_000 context window.
        let context = Context {
            system_prompt: None,
            messages: vec![crate::types::Message::User(crate::types::UserMessage {
                content: crate::types::UserMessageContent::Text("x".repeat(40_000)),
                timestamp: 0,
                rest: Map::default(),
            })],
            tools: None,
        };
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
        let signal = tokio_util::sync::CancellationToken::new();
        let options = SimpleStreamOptions {
            base: StreamOptions {
                signal: Some(signal.clone()),
                on_payload: Some(std::sync::Arc::new({
                    let captured = std::sync::Arc::clone(&captured);
                    move |payload: Value, _model: &Model| {
                        *captured.lock().unwrap() = Some(payload);
                        signal.cancel();
                        None
                    }
                })),
                ..Default::default()
            },
            reasoning: Some(ModelThinkingLevel::High),
            thinking_budgets: None,
        };

        crate::stream::stream_simple(&model, &context, Some(options))
            .expect("bedrock-converse-stream provider is registered")
            .collect()
            .await;

        let payload = captured.lock().unwrap().take().expect("payload captured");
        assert_eq!(
            payload["inferenceConfig"]["maxTokens"].as_u64(),
            Some(10_000),
            "combined maxTokens must not overflow available context window: {payload}"
        );
        assert_eq!(
            payload["additionalModelRequestFields"]["thinking"]["budget_tokens"].as_u64(),
            Some(10_000 - 1_024),
            "thinking budget shrinks to keep valid response room: {payload}"
        );
    }

    /// A scripted h2c converse-stream endpoint: 200 + the given event-stream body + a clean
    /// `END_STREAM` (the HTTP-layer EOF). Drives the real transport and receive loop; no AWS
    /// endpoint is needed (mirrors the h2 wire-test mocks).
    async fn converse_stream_endpoint(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

        fn frame(ftype: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(9 + payload.len());
            // Test frames are tiny; the HTTP/2 length prefix is 24 bits (u32 wire with the top byte dropped).
            #[allow(clippy::cast_possible_truncation)]
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
            out.push(ftype);
            out.push(flags);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out.extend_from_slice(payload);
            out
        }

        /// HPACK: indexed `:status` 200 (0x88) + literal content-type (name index 31).
        fn response_headers() -> Vec<u8> {
            let content_type = b"application/vnd.amazon.eventstream";
            // HPACK literal lengths are u8; the fixed test content-type is 33 bytes.
            #[allow(clippy::cast_possible_truncation)]
            let mut block = vec![0x88, 0x0f, 0x10, content_type.len() as u8];
            block.extend_from_slice(content_type);
            block
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Drain the client preface and settings until the request HEADERS arrive.
            let mut preface = vec![0u8; PREFACE.len()];
            socket.read_exact(&mut preface).await.unwrap();
            loop {
                let mut header = [0u8; 9];
                socket.read_exact(&mut header).await.unwrap();
                let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
                let mut payload = vec![0u8; length];
                if length > 0 {
                    socket.read_exact(&mut payload).await.unwrap();
                }
                if header[3] == 0x4 && header[4] & 0x1 == 0 {
                    socket.write_all(&frame(0x4, 0x1, 0, &[])).await.unwrap();
                }
                if header[3] == 0x1 && header[4] & 0x4 != 0 {
                    break;
                }
            }
            socket
                .write_all(&frame(0x1, 0x4, 1, &response_headers()))
                .await
                .unwrap();
            // The whole body in one DATA frame with END_STREAM: the clean HTTP EOF.
            socket.write_all(&frame(0x0, 0x1, 1, &body)).await.unwrap();
            // Hold the socket open until the client is done; the stream already ended cleanly.
            let mut rest = Vec::new();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                socket.read_to_end(&mut rest),
            )
            .await;
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    /// One minimal otherwise-valid `ConverseStream` reply: messageStart, messageStop, then a
    /// `metadata` event whose trailing message CRC is corrupted (discussion #4456's regression
    /// case), all framed exactly as the wire sends them.
    fn converse_stream_body_with_corrupt_metadata_crc() -> Vec<u8> {
        use crate::providers::bedrock::eventstream::test_support::frame;
        let mut body = frame("messageStart", br#"{"role":"assistant"}"#);
        body.extend(frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"settled text"}}"#,
        ));
        body.extend(frame("messageStop", br#"{"stopReason":"end_turn"}"#));
        let mut metadata = frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        );
        let last = metadata.len() - 1;
        metadata[last] ^= 0xFF;
        body.extend(metadata);
        body
    }

    /// Discussion #4456 regression: a corrupt-checksum `metadata` event followed by a clean HTTP
    /// EOF must surface as a stream error — never a `Done` whose usage stays at the zero default.
    #[tokio::test]
    async fn corrupt_metadata_crc_then_clean_eof_errors_the_stream() {
        let url = converse_stream_endpoint(converse_stream_body_with_corrupt_metadata_crc()).await;
        let model = Model {
            base_url: url,
            ..test_model("test-model")
        };
        // The bearer token skips SigV4/credential resolution: the request reaches the mock as-is.
        let options = BedrockOptions {
            bearer_token: Some("token".into()),
            ..Default::default()
        };
        let (writer, _reader) = create_assistant_message_event_stream();
        let mut output = crate::event_stream::initial_assistant_message(
            API_BEDROCK_CONVERSE_STREAM,
            "bedrock",
            &model.id,
        );
        let error = run_stream(
            &model,
            &Context::default(),
            Some(&options),
            &mut output,
            &writer,
            Some(crate::providers::bedrock::h2::BedrockTransport::H2Cleartext),
        )
        .await
        .expect_err("a corrupt checksum must fail the stream, not end it cleanly");
        assert!(
            error.to_string().to_lowercase().contains("checksum"),
            "unexpected error: {error}"
        );
        // The valid frames sharing the final chunk with the corrupt frame still settled into
        // the partial reply before the error failed the request.
        let text = output
            .content
            .iter()
            .filter_map(|block| match block {
                crate::types::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(text, "settled text");
    }

    /// The valid counterpart: the same reply with intact checksums completes on the clean EOF and
    /// records the reported usage.
    #[tokio::test]
    async fn valid_converse_stream_completes_with_usage() {
        use crate::providers::bedrock::eventstream::test_support::frame;
        let mut body = frame("messageStart", br#"{"role":"assistant"}"#);
        body.extend(frame("messageStop", br#"{"stopReason":"end_turn"}"#));
        body.extend(frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        ));

        let url = converse_stream_endpoint(body).await;
        let model = Model {
            base_url: url,
            ..test_model("test-model")
        };
        let options = BedrockOptions {
            bearer_token: Some("token".into()),
            ..Default::default()
        };
        let (writer, _reader) = create_assistant_message_event_stream();
        let mut output = crate::event_stream::initial_assistant_message(
            API_BEDROCK_CONVERSE_STREAM,
            "bedrock",
            &model.id,
        );
        run_stream(
            &model,
            &Context::default(),
            Some(&options),
            &mut output,
            &writer,
            Some(crate::providers::bedrock::h2::BedrockTransport::H2Cleartext),
        )
        .await
        .expect("a valid stream must complete on the clean EOF");
        assert_eq!(output.stop_reason, StopReason::Stop);
        assert_eq!(output.usage.input, 10);
        assert_eq!(output.usage.output, 5);
    }

    #[tokio::test]
    async fn mutated_metadata_prelude_length_at_eof_errors_the_stream() {
        use crate::providers::bedrock::eventstream::test_support::frame;
        let mut body = frame("messageStart", br#"{"role":"assistant"}"#);
        body.extend(frame("messageStop", br#"{"stopReason":"end_turn"}"#));
        let mut metadata = frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        );
        metadata[3] ^= 0x04;
        body.extend(metadata);

        let url = converse_stream_endpoint(body).await;
        let model = Model {
            base_url: url,
            ..test_model("test-model")
        };
        let options = BedrockOptions {
            bearer_token: Some("token".into()),
            ..Default::default()
        };
        let (writer, _reader) = create_assistant_message_event_stream();
        let mut output = crate::event_stream::initial_assistant_message(
            API_BEDROCK_CONVERSE_STREAM,
            "bedrock",
            &model.id,
        );
        let error = run_stream(
            &model,
            &Context::default(),
            Some(&options),
            &mut output,
            &writer,
            Some(crate::providers::bedrock::h2::BedrockTransport::H2Cleartext),
        )
        .await
        .expect_err("mutated prelude length must fail the stream, not report clean stop");
        assert!(
            error
                .to_string()
                .to_lowercase()
                .contains("prelude checksum"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn truncated_trailing_metadata_frame_at_eof_errors_the_stream() {
        use crate::providers::bedrock::eventstream::test_support::frame;
        let mut body = frame("messageStart", br#"{"role":"assistant"}"#);
        body.extend(frame("messageStop", br#"{"stopReason":"end_turn"}"#));
        let metadata = frame(
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5}}"#,
        );
        body.extend(&metadata[..metadata.len() - 4]);

        let url = converse_stream_endpoint(body).await;
        let model = Model {
            base_url: url,
            ..test_model("test-model")
        };
        let options = BedrockOptions {
            bearer_token: Some("token".into()),
            ..Default::default()
        };
        let (writer, _reader) = create_assistant_message_event_stream();
        let mut output = crate::event_stream::initial_assistant_message(
            API_BEDROCK_CONVERSE_STREAM,
            "bedrock",
            &model.id,
        );
        let error = run_stream(
            &model,
            &Context::default(),
            Some(&options),
            &mut output,
            &writer,
            Some(crate::providers::bedrock::h2::BedrockTransport::H2Cleartext),
        )
        .await
        .expect_err("truncated trailing frame at EOF must fail the stream");
        assert!(
            error.to_string().to_lowercase().contains("truncated"),
            "unexpected error: {error}"
        );
    }

    fn test_model(id: &str) -> Model {
        Model {
            id: id.into(),
            name: "claude".into(),
            api: API_BEDROCK_CONVERSE_STREAM.into(),
            provider: "amazon-bedrock".into(),
            base_url: String::new(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 200_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
            serving: None,
        }
    }
}
