//! ACP wire types: the method surface, `session/update` payload shapes,
//! and prompt-block parsing. The served surface is the TS product's plus
//! the stable `session/list` and `session/load`; other ACP-spec methods
//! (`session/resume`, `session/read`, `session/clone`, cwd adoption) are
//! not served.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `initialize` result payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u64,
    pub agent_capabilities: AgentCapabilities,
    pub agent_info: AgentInfo,
    #[serde(rename = "_meta")]
    pub meta: Value,
}

/// What the agent can do, advertised in `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub prompt_capabilities: PromptCapabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_capabilities: Option<McpCapabilities>,
    pub session_capabilities: SessionCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    pub image: bool,
    pub embedded_context: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCapabilities {
    pub http: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub close: CloseCapability,
    pub list: ListCapability,
}

/// `{}`: present means `session/close` is served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CloseCapability {}

/// `{}`: present means `session/list` is served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ListCapability {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub name: String,
    pub title: String,
    pub version: String,
}

/// The agent-facing classification of a tool call (`kind` field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpToolKind {
    #[serde(rename = "read")]
    Read,
    #[serde(rename = "edit")]
    Edit,
    #[serde(rename = "delete")]
    Delete,
    #[serde(rename = "move")]
    Move,
    #[serde(rename = "search")]
    Search,
    #[serde(rename = "execute")]
    Execute,
    #[serde(rename = "think")]
    Think,
    #[serde(rename = "fetch")]
    Fetch,
    #[serde(rename = "other")]
    Other,
}

impl AcpToolKind {
    /// The kind map: the model-facing tool is the Python REPL; bash is the
    /// secondary escape hatch.
    pub fn of_tool(tool_name: &str) -> AcpToolKind {
        match tool_name {
            name if pa_types::ai::is_python_tool_name(name) => AcpToolKind::Execute,
            "bash" => AcpToolKind::Execute,
            "read" => AcpToolKind::Read,
            "edit" | "write" => AcpToolKind::Edit,
            _ => AcpToolKind::Other,
        }
    }
}

/// The lifecycle status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// The terminal stop reason of a `session/prompt` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpStopReason {
    #[serde(rename = "end_turn")]
    EndTurn,
    #[serde(rename = "max_tokens")]
    MaxTokens,
    #[serde(rename = "max_turn_requests")]
    MaxTurnRequests,
    #[serde(rename = "refusal")]
    Refusal,
    #[serde(rename = "cancelled")]
    Cancelled,
}

/// Cumulative session cost (ACP `Cost`, matching `agent-client-protocol`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpCost {
    pub amount: f64,
    pub currency: String,
}

/// Aggregated token usage for a `session/prompt` turn (ACP `Usage`, matching
/// `agent-client-protocol`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpUsage {
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thought_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_write_tokens: Option<u64>,
}

impl AcpUsage {
    /// Fold one assistant model call's usage into this turn's totals.
    pub fn add(&mut self, call: &super::wire_events::AssistantUsage) {
        self.input_tokens = self.input_tokens.saturating_add(call.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(call.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(call.total_tokens);
        if let Some(read) = call.cached_read_tokens {
            *self.cached_read_tokens.get_or_insert(0) =
                self.cached_read_tokens.unwrap_or(0).saturating_add(read);
        }
        if let Some(write) = call.cached_write_tokens {
            *self.cached_write_tokens.get_or_insert(0) =
                self.cached_write_tokens.unwrap_or(0).saturating_add(write);
        }
    }
}

/// The `session/prompt` result (`PromptResponse`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AcpStopReasonResponse {
    #[serde(rename = "stopReason")]
    pub stop_reason: AcpStopReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<AcpUsage>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// The `session/update` payload body (the `update` object).
///
/// Every variant carries its TS `sessionUpdate` tag; fields are the exact
/// wire names ACP clients read.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "sessionUpdate")]
pub enum AcpSessionUpdate {
    /// A user message of a replayed conversation (`session/load`).
    #[serde(rename = "user_message_chunk")]
    UserMessageChunk { content: TextBlock },
    /// A streaming chunk of the assistant's visible answer.
    #[serde(rename = "agent_message_chunk")]
    AgentMessageChunk {
        #[serde(rename = "messageId")]
        message_id: String,
        content: TextBlock,
    },
    /// A streaming chunk of the assistant's reasoning.
    #[serde(rename = "agent_thought_chunk")]
    AgentThoughtChunk {
        #[serde(rename = "messageId")]
        message_id: String,
        content: TextBlock,
    },
    /// A tool call started executing.
    #[serde(rename = "tool_call")]
    ToolCall {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        title: String,
        kind: AcpToolKind,
        status: AcpToolStatus,
        #[serde(rename = "rawInput")]
        raw_input: Value,
    },
    /// A tool call progressed or finished.
    #[serde(rename = "tool_call_update")]
    ToolCallUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<AcpToolStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    /// Namespaced prime-agent state (compaction, quiescence, ...).
    #[serde(rename = "session_info_update")]
    SessionInfoUpdate {
        #[serde(rename = "_meta")]
        meta: Value,
    },
    /// The session's configuration options changed (TS #2455): the
    /// full set with current values, connection-scoped.
    #[serde(rename = "config_option_update")]
    ConfigOptionUpdate {
        #[serde(rename = "configOptions")]
        config_options: Vec<super::config_options::SessionConfigOption>,
    },
    /// Context-window usage and cumulative session cost (ACP `UsageUpdate`).
    #[serde(rename = "usage_update")]
    UsageUpdate {
        used: u64,
        size: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<AcpCost>,
    },
}

impl AcpSessionUpdate {
    /// Serialize to the wire value. `ToolCallUpdate::meta` carries a
    /// namespaced `_meta` payload (see [`meta::prime_agent_meta`]); the
    /// producer merges its correlation fields into that payload afterwards.
    pub fn to_bare_value(&self) -> Value {
        serde_json::to_value(self).expect("session updates serialize")
    }
}

/// `{ "type": "text", "text": ... }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

impl TextBlock {
    pub fn new(text: impl Into<String>) -> Self {
        TextBlock {
            kind: "text".to_string(),
            text: text.into(),
        }
    }
}

/// Content blocks carried inside an ACP `tool_call_update` content wrapper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToolCallContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// `{ "type": "content", "content": { ... } }` — the tool-call update shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: ToolCallContentBlock,
}

impl ToolCallContent {
    pub fn new(text: impl Into<String>) -> Self {
        ToolCallContent {
            kind: "content".to_string(),
            content: ToolCallContentBlock::Text { text: text.into() },
        }
    }

    pub fn image(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        ToolCallContent {
            kind: "content".to_string(),
            content: ToolCallContentBlock::Image {
                data: data.into(),
                mime_type: mime_type.into(),
            },
        }
    }
}

/// A prompt whose blocks could not be admitted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptBlockError {
    #[error("image block requires base64 `data` and `mimeType` strings")]
    InvalidImage,
}

/// Split ACP prompt blocks into the text and images the agent accepts.
///
/// Image, embedded-resource, and resource-link blocks are advertised in
/// `initialize`, so they must actually reach the model: dropping them would
/// let a client believe a pasted screenshot was accepted.
pub fn parse_prompt_blocks(
    prompt: &[Value],
) -> Result<(String, Vec<ImageBlock>), PromptBlockError> {
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<ImageBlock> = Vec::new();
    for block in prompt {
        let Some(object) = block.as_object() else {
            continue;
        };
        let kind = object.get("type").and_then(Value::as_str);
        match kind {
            Some("text") => {
                if let Some(text) = object.get("text").and_then(Value::as_str) {
                    texts.push(text.to_string());
                }
            }
            Some("image") => {
                let data = object.get("data").and_then(Value::as_str);
                let mime_type = object.get("mimeType").and_then(Value::as_str);
                match (data, mime_type) {
                    (Some(data), Some(mime_type)) => images.push(ImageBlock {
                        data: data.to_string(),
                        mime_type: mime_type.to_string(),
                    }),
                    _ => return Err(PromptBlockError::InvalidImage),
                }
            }
            Some("resource") => {
                let resource = object.get("resource");
                let text = resource.and_then(|r| r.get("text")).and_then(Value::as_str);
                let uri = resource.and_then(|r| r.get("uri")).and_then(Value::as_str);
                if let Some(text) = text {
                    let uri = uri.map(|uri| format!("{uri}\n")).unwrap_or_default();
                    texts.push(format!("{uri}{text}"));
                }
            }
            Some("resource_link") => {
                if let Some(uri) = object.get("uri").and_then(Value::as_str) {
                    texts.push(uri.to_string());
                }
            }
            _ => {}
        }
    }
    Ok((texts.join("\n"), images))
}

/// An image block admitted into a prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageBlock {
    pub data: String,
    pub mime_type: String,
}

/// The prompt content admitted into a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct AdmittedPrompt {
    pub text: String,
    pub images: Vec<ImageBlock>,
}

impl AdmittedPrompt {
    pub fn parse(prompt: &[Value]) -> Result<AdmittedPrompt, PromptBlockError> {
        let (text, images) = parse_prompt_blocks(prompt)?;
        Ok(AdmittedPrompt { text, images })
    }
}

fn parse_wait_for_background_jobs(params: &Value) -> Option<bool> {
    params
        .pointer("/_meta/waitForBackgroundJobs")
        .and_then(Value::as_bool)
}

/// The `session/new` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSessionParams {
    pub cwd: Option<String>,
    pub mcp_servers: Vec<Value>,
    pub wait_for_background_jobs: Option<bool>,
}

impl NewSessionParams {
    /// Parse `session/new` params. Unknown fields are ignored, matching the
    /// TS SDK's tolerance of forward-compatible params.
    pub fn parse(params: &Value) -> NewSessionParams {
        NewSessionParams {
            cwd: params.get("cwd").and_then(Value::as_str).map(String::from),
            mcp_servers: params
                .get("mcpServers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            wait_for_background_jobs: parse_wait_for_background_jobs(params),
        }
    }
}

/// The `session/prompt` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptParams {
    pub session_id: String,
    pub prompt: Vec<Value>,
    pub wait_for_background_jobs: Option<bool>,
}

impl PromptParams {
    pub fn parse(params: &Value) -> PromptParams {
        PromptParams {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            prompt: params
                .get("prompt")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            wait_for_background_jobs: parse_wait_for_background_jobs(params),
        }
    }
}

/// The `_session/steering` extension request params: the text blocks join
/// with newlines; `messageId` dedupes retries within the session.
#[derive(Debug, Clone, PartialEq)]
pub struct SteeringParams {
    pub session_id: String,
    pub text: String,
    pub message_id: Option<String>,
}

impl SteeringParams {
    /// `Err` is the invalid-params reason.
    pub fn parse(params: &Value) -> Result<SteeringParams, &'static str> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or("sessionId must be a string")?;
        let texts = params
            .get("prompt")
            .and_then(Value::as_array)
            .filter(|blocks| !blocks.is_empty())
            .and_then(|blocks| {
                blocks
                    .iter()
                    .map(|block| {
                        (block.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| block.get("text").and_then(Value::as_str))
                            .flatten()
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("steering requires text content blocks")?;
        let text = texts.join("\n");
        if text.trim().is_empty() {
            return Err("steering text must not be blank");
        }
        let message_id = match params.get("messageId") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(_) => return Err("messageId must be a non-empty string"),
        };
        Ok(SteeringParams {
            session_id: session_id.to_string(),
            text,
            message_id,
        })
    }
}

/// The `session/set_config_option` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct SetConfigOptionParams {
    pub session_id: String,
    pub config_id: String,
    pub value: Value,
}

impl SetConfigOptionParams {
    /// Parse `session/set_config_option` params. The value stays raw: the
    /// handler treats a non-string value as an invalid option (the TS
    /// handler's `typeof value === "string"` gate).
    pub fn parse(params: &Value) -> SetConfigOptionParams {
        SetConfigOptionParams {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            config_id: params
                .get("configId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            value: params.get("value").cloned().unwrap_or(Value::Null),
        }
    }
}

/// The `_session/rename` extension request params.
#[derive(Debug, Clone, PartialEq)]
pub struct RenameSessionParams {
    pub session_id: String,
    pub title: Option<String>,
}

impl RenameSessionParams {
    pub fn parse(params: &Value) -> RenameSessionParams {
        RenameSessionParams {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            title: params
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
        }
    }
}

/// The initialize result with the served capability set.
pub fn initialize_result(product_version: &str) -> InitializeResult {
    InitializeResult {
        protocol_version: 1,
        agent_capabilities: AgentCapabilities {
            load_session: true,
            prompt_capabilities: PromptCapabilities {
                image: true,
                embedded_context: true,
            },
            mcp_capabilities: Some(McpCapabilities { http: true }),
            session_capabilities: SessionCapabilities {
                close: CloseCapability::default(),
                list: ListCapability::default(),
            },
        },
        agent_info: AgentInfo {
            name: "prime-agent".to_string(),
            title: "Prime Agent".to_string(),
            version: product_version.to_string(),
        },
        meta: {
            let mut meta =
                super::meta::prime_agent_meta(&super::meta::PrimeAgentSessionMeta::default());
            meta["steering"] = serde_json::json!({ "supported": true });
            meta
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_result_matches_the_served_surface() {
        let value = serde_json::to_value(initialize_result("9.9.9")).unwrap();
        assert_eq!(
            value,
            json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": { "image": true, "embeddedContext": true },
                    "mcpCapabilities": { "http": true },
                    "sessionCapabilities": { "close": {}, "list": {} },
                },
                "agentInfo": { "name": "prime-agent", "title": "Prime Agent", "version": "9.9.9" },
                "_meta": {
                    "ai.primeintellect.prime-agent": {},
                    "steering": { "supported": true },
                },
            })
        );
    }

    #[test]
    fn tool_kind_map_matches_the_ts_map() {
        assert_eq!(AcpToolKind::of_tool("python_repl"), AcpToolKind::Execute);
        assert_eq!(AcpToolKind::of_tool("bash"), AcpToolKind::Execute);
        assert_eq!(AcpToolKind::of_tool("read"), AcpToolKind::Read);
        assert_eq!(AcpToolKind::of_tool("edit"), AcpToolKind::Edit);
        assert_eq!(AcpToolKind::of_tool("write"), AcpToolKind::Edit);
        assert_eq!(AcpToolKind::of_tool("fetch"), AcpToolKind::Other);
    }

    #[test]
    fn prompt_blocks_split_text_and_images() {
        let prompt = json!([
            { "type": "text", "text": "hello" },
            { "type": "image", "data": "AAAA", "mimeType": "image/png" },
            { "type": "resource", "resource": { "uri": "file:///x", "text": "body" } },
            { "type": "resource_link", "uri": "https://example" },
            { "type": "unknown", "nonsense": true },
        ]);
        let (text, images) = parse_prompt_blocks(prompt.as_array().unwrap()).unwrap();
        assert_eq!(text, "hello\nfile:///x\nbody\nhttps://example");
        assert_eq!(
            images,
            vec![ImageBlock {
                data: "AAAA".into(),
                mime_type: "image/png".into()
            }]
        );
    }

    #[test]
    fn malformed_image_block_is_rejected() {
        let prompt = json!([{ "type": "image", "data": "AAAA" }]);
        let error = parse_prompt_blocks(prompt.as_array().unwrap()).unwrap_err();
        assert_eq!(error, PromptBlockError::InvalidImage);
    }

    #[test]
    fn config_option_update_carries_the_ts_tag_and_payload() {
        let update = AcpSessionUpdate::ConfigOptionUpdate {
            config_options: vec![super::super::config_options::SessionConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                kind: "select",
                category: "model".to_string(),
                current_value: r#"["faux","faux-1"]"#.to_string(),
                options: vec![super::super::config_options::SessionConfigSelectOption {
                    value: r#"["faux","faux-1"]"#.to_string(),
                    name: "Faux Model (faux)".to_string(),
                }],
            }],
        };
        let value = update.to_bare_value();
        assert_eq!(value["sessionUpdate"], "config_option_update");
        assert_eq!(value["configOptions"][0]["id"], "model");
        assert_eq!(value["configOptions"][0]["type"], "select");
        assert_eq!(
            value["configOptions"][0]["currentValue"],
            r#"["faux","faux-1"]"#
        );
        assert_eq!(
            value["configOptions"][0]["options"][0]["value"],
            r#"["faux","faux-1"]"#
        );
    }

    #[test]
    fn update_variants_carry_the_ts_tags() {
        let chunk = AcpSessionUpdate::AgentMessageChunk {
            message_id: "m1".into(),
            content: TextBlock::new("hi"),
        };
        assert_eq!(
            chunk.to_bare_value()["sessionUpdate"],
            "agent_message_chunk"
        );
        let call = AcpSessionUpdate::ToolCall {
            tool_call_id: "t1".into(),
            title: "Python cell".into(),
            kind: AcpToolKind::Execute,
            status: AcpToolStatus::InProgress,
            raw_input: json!({ "code": "1+1" }),
        };
        let value = call.to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["kind"], "execute");
        assert_eq!(value["status"], "in_progress");
        let update = AcpSessionUpdate::ToolCallUpdate {
            tool_call_id: "t1".into(),
            status: Some(AcpToolStatus::Completed),
            content: Some(vec![ToolCallContent::new("42")]),
            meta: None,
        };
        let value = update.to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert_eq!(value["content"][0]["type"], "content");
        assert_eq!(value["content"][0]["content"]["text"], "42");
    }

    #[test]
    fn usage_update_and_prompt_response_match_acp_schema() {
        let update = AcpSessionUpdate::UsageUpdate {
            used: 180,
            size: 128_000,
            cost: Some(AcpCost {
                amount: 0.0042,
                currency: "USD".to_string(),
            }),
        };
        assert_eq!(
            update.to_bare_value(),
            json!({
                "sessionUpdate": "usage_update",
                "used": 180,
                "size": 128_000,
                "cost": {
                    "amount": 0.0042,
                    "currency": "USD",
                },
            })
        );
        let response = AcpStopReasonResponse {
            stop_reason: AcpStopReason::EndTurn,
            usage: Some(AcpUsage {
                total_tokens: 180,
                input_tokens: 100,
                output_tokens: 50,
                thought_tokens: None,
                cached_read_tokens: Some(20),
                cached_write_tokens: Some(10),
            }),
            meta: Some(json!({
                "ai.prime.acp/semantic-edges-v1": {
                    "edges": [{
                        "source_request_id": "req-1",
                        "target_request_id": "req-2",
                        "type": "continuation",
                    }]
                }
            })),
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            json!({
                "stopReason": "end_turn",
                "usage": {
                    "totalTokens": 180,
                    "inputTokens": 100,
                    "outputTokens": 50,
                    "cachedReadTokens": 20,
                    "cachedWriteTokens": 10,
                },
                "_meta": {
                    "ai.prime.acp/semantic-edges-v1": {
                        "edges": [{
                            "source_request_id": "req-1",
                            "target_request_id": "req-2",
                            "type": "continuation",
                        }]
                    }
                }
            })
        );
    }

    #[test]
    fn wait_for_background_jobs_meta_parses_for_new_session_and_prompt() {
        let new_default = NewSessionParams::parse(&json!({}));
        assert_eq!(new_default.wait_for_background_jobs, None);
        let new_enabled = NewSessionParams::parse(&json!({
            "_meta": { "waitForBackgroundJobs": true }
        }));
        assert_eq!(new_enabled.wait_for_background_jobs, Some(true));
        let prompt_disabled = PromptParams::parse(&json!({
            "sessionId": "s1",
            "prompt": [],
            "_meta": { "waitForBackgroundJobs": false }
        }));
        assert_eq!(prompt_disabled.wait_for_background_jobs, Some(false));
    }
}
