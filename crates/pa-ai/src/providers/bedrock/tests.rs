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
            secret_access_key: String::from_utf8(vec![b'k'; 40]).expect("ascii test key"),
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
