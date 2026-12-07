//! Session JSONL entry format (TS `session-manager.ts` entries, `messages.ts` message roles):
//! append-only JSONL - the first line is a [`FileEntry::Header`], every following line is one
//! [`FileEntry`] entry. Entry timestamps are ISO-8601 strings; message timestamps are Unix
//! milliseconds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::{
    AssistantMessage, ServiceTier, ToolResultMessage, Usage, UserContent, UserMessage,
};
use crate::JsonMap;

/// Git repository identity captured alongside session headers and `git_state` entries.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// First line of a session file (`type: "session"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    /// Session format version; v1 sessions have no `version` field. Field order must byte-match the
    /// TS session file's first line (`preserve_order`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// A single file name: the session's artifact dir joins it under
    /// `session-artifacts/`, so a header id that names another path is a
    /// malformed header.
    #[serde(deserialize_with = "deserialize_session_id")]
    pub id: String,
    /// ISO-8601 creation timestamp.
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlm_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitContext>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

fn deserialize_session_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let id = String::deserialize(deserializer)?;
    if matches!(id.as_str(), "" | "." | "..") || id.contains(['/', '\\', ':']) {
        return Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(&id),
            &"a session id that is a single file name",
        ));
    }
    Ok(id)
}

// ---------------------------------------------------------------------------
// Coding-agent message roles (JSONL `message` entries)
// ---------------------------------------------------------------------------

/// `role: "bashExecution"`: a `!`-command execution, rendered as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionMessage {
    pub command: String,
    pub output: String,
    /// Exit status; absent while the command is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// True excludes this message from LLM context (`!!` prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_from_context: Option<bool>,
}

/// The missing-clock fill for [`CustomMessage::timestamp`].
#[allow(clippy::cast_possible_truncation)] // epoch millis fit u64 for ~584M years
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// `role: "custom"`: bookkeeping message with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: UserContent,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Unix timestamp in milliseconds. An injected row from an external
    /// client may omit it: the default fills the clock at parse. Field
    /// defaults apply through the internally tagged enum and the
    /// `flatten` catch-all.
    #[serde(default = "now_millis")]
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `role: "branchSummary"`: summary of a branch the conversation returned from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryMessage {
    pub summary: String,
    pub from_id: String,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

/// `role: "compactionSummary"`: compaction result presented as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSummaryMessage {
    pub summary: String,
    pub tokens_before: u64,
    /// Retained messages that precede this summary in transcript presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_message_count: Option<u64>,
    /// User instructions that guided the summary (`/compact <instructions>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Harness digest snapshot attached mechanically at compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<String>,
    /// Fingerprint of the harness state behind `harness_digest`; lets cold
    /// boundaries skip re-delivery (TS #2400).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_state_fingerprint: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
}

/// Conversation message stored in `message` entries: the provider-facing
/// messages from [`crate::ai`] plus the coding-agent-only roles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum AgentMessage {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    BashExecution(BashExecutionMessage),
    Custom(CustomMessage),
    BranchSummary(BranchSummaryMessage),
    CompactionSummary(CompactionSummaryMessage),
}

/// `type: "message"`: one conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMessageEntry {
    pub message: AgentMessage,
}

/// `type: "thinking_level_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelChangeEntry {
    pub thinking_level: String,
}

/// `type: "service_tier_change"`; `serviceTier` may be an explicit null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceTierChangeEntry {
    #[serde(default, deserialize_with = "deserialize_nullable_service_tier")]
    pub service_tier: Option<ServiceTier>,
}

fn deserialize_nullable_service_tier<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ServiceTier>, D::Error> {
    let value: Option<ServiceTier> = Option::deserialize(deserializer)?;
    Ok(value)
}

/// `type: "model_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChangeEntry {
    pub provider: String,
    pub model_id: String,
}

/// `type: "compaction"`: compaction performed at this point in the tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Harness digest snapshot taken at compaction time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<String>,
    /// Fingerprint of the harness state behind `harness_digest`; lets cold
    /// boundaries skip re-delivery (TS #2400).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_state_fingerprint: Option<String>,
}

/// `type: "branch_summary"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryEntry {
    pub from_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// `type: "custom"`: opaque custom data with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntry {
    pub custom_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `type: "child_usage_attributed"`: a legacy RLM child usage delta folded
/// into a parent assistant message. Read for old transcripts; never written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildUsageAttributionEntry {
    pub target_id: String,
    pub child_usage: Usage,
    pub aggregate_usage: Usage,
    /// Fields old writers recorded (the `origin` label), kept verbatim.
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `type: "label"`: a tree-node label set from the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelEntry {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `type: "session_info"`: session display name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `type: "session_state"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub status: SessionStateStatus,
}

/// Lifecycle status of a session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStateStatus {
    Active,
    Archived,
    Crash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStateEntry {
    pub state: SessionState,
}

/// `type: "git_state"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStateEntry {
    pub git: GitContext,
}

/// `type: "tool_started"`: a tool call issued to a tool (call id, tool name,
/// the call arguments) written when the call starts, so the trace shows an
/// in-flight call before its result row exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStartedEntry {
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Value,
}

/// `type: "tool_progress"`: heartbeat row for a still-running tool call
/// (`elapsedMs` since the call started); quiet for short calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolProgressEntry {
    pub tool_call_id: String,
    pub tool_name: String,
    pub elapsed_ms: u64,
}

/// `type: "custom_message"`: a custom message preserved verbatim for replay
/// (content/details/display round-trip through session restore).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageEntry {
    pub custom_type: String,
    pub content: UserContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub display: bool,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// One line of a session JSONL file: the header on line one, then tree entries sharing `id`,
/// `parentId` (null at the root), and an ISO-8601 `timestamp`; the `type` tag selects the payload.
///
/// Deserialization is catch-all like the TS loader: an unknown `type`, or a known kind whose
/// payload fails validation, degrades verbatim to [`FileEntry::Unknown`] instead of failing the
/// whole session load.
#[derive(Debug, Clone, PartialEq)]
pub enum FileEntry {
    Header {
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        base: EntryBase,
    },
    ToolStarted {
        payload: ToolStartedEntry,
        base: EntryBase,
    },
    ToolProgress {
        payload: ToolProgressEntry,
        base: EntryBase,
    },
    ThinkingLevelChange {
        payload: ThinkingLevelChangeEntry,
        base: EntryBase,
    },
    ServiceTierChange {
        payload: ServiceTierChangeEntry,
        base: EntryBase,
    },
    ModelChange {
        payload: ModelChangeEntry,
        base: EntryBase,
    },
    Compaction {
        payload: CompactionEntry,
        base: EntryBase,
    },
    BranchSummary {
        payload: BranchSummaryEntry,
        base: EntryBase,
    },
    Custom {
        payload: CustomEntry,
        base: EntryBase,
    },
    ChildUsageAttributed {
        payload: ChildUsageAttributionEntry,
        base: EntryBase,
    },
    Label {
        payload: LabelEntry,
        base: EntryBase,
    },
    SessionInfo {
        payload: SessionInfoEntry,
        base: EntryBase,
    },
    SessionState {
        payload: SessionStateEntry,
        base: EntryBase,
    },
    GitState {
        payload: GitStateEntry,
        base: EntryBase,
    },
    CustomMessage {
        payload: CustomMessageEntry,
        base: EntryBase,
    },
    /// An entry this version does not model (unknown `type` tag or failed
    /// payload); preserved verbatim.
    Unknown {
        rest: JsonMap,
    },
}

/// Internally-tagged deserialization form of [`FileEntry`] over the known
/// types; [`FileEntry`] falls back to [`FileEntry::Unknown`] for the rest.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum KnownFileEntry {
    #[serde(rename = "session")]
    Header {
        #[serde(flatten)]
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        #[serde(flatten)]
        base: EntryBase,
    },
    ToolStarted {
        #[serde(flatten)]
        payload: ToolStartedEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ToolProgress {
        #[serde(flatten)]
        payload: ToolProgressEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ThinkingLevelChange {
        #[serde(flatten)]
        payload: ThinkingLevelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ServiceTierChange {
        #[serde(flatten)]
        payload: ServiceTierChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ModelChange {
        #[serde(flatten)]
        payload: ModelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Compaction {
        #[serde(flatten)]
        payload: CompactionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    BranchSummary {
        #[serde(flatten)]
        payload: BranchSummaryEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Custom {
        #[serde(flatten)]
        payload: CustomEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ChildUsageAttributed {
        #[serde(flatten)]
        payload: ChildUsageAttributionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Label {
        #[serde(flatten)]
        payload: LabelEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionInfo {
        #[serde(flatten)]
        payload: SessionInfoEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionState {
        #[serde(flatten)]
        payload: SessionStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    GitState {
        #[serde(flatten)]
        payload: GitStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    CustomMessage {
        #[serde(flatten)]
        payload: CustomMessageEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
}

impl From<KnownFileEntry> for FileEntry {
    fn from(entry: KnownFileEntry) -> Self {
        match entry {
            KnownFileEntry::Header { header } => Self::Header { header },
            KnownFileEntry::Message { message, base } => Self::Message { message, base },
            KnownFileEntry::ToolStarted { payload, base } => Self::ToolStarted { payload, base },
            KnownFileEntry::ToolProgress { payload, base } => Self::ToolProgress { payload, base },
            KnownFileEntry::ThinkingLevelChange { payload, base } => {
                Self::ThinkingLevelChange { payload, base }
            }
            KnownFileEntry::ServiceTierChange { payload, base } => {
                Self::ServiceTierChange { payload, base }
            }
            KnownFileEntry::ModelChange { payload, base } => Self::ModelChange { payload, base },
            KnownFileEntry::Compaction { payload, base } => Self::Compaction { payload, base },
            KnownFileEntry::BranchSummary { payload, base } => {
                Self::BranchSummary { payload, base }
            }
            KnownFileEntry::Custom { payload, base } => Self::Custom { payload, base },
            KnownFileEntry::ChildUsageAttributed { payload, base } => {
                Self::ChildUsageAttributed { payload, base }
            }
            KnownFileEntry::Label { payload, base } => Self::Label { payload, base },
            KnownFileEntry::SessionInfo { payload, base } => Self::SessionInfo { payload, base },
            KnownFileEntry::SessionState { payload, base } => Self::SessionState { payload, base },
            KnownFileEntry::GitState { payload, base } => Self::GitState { payload, base },
            KnownFileEntry::CustomMessage { payload, base } => {
                Self::CustomMessage { payload, base }
            }
        }
    }
}

const BASE_KEYS: [&str; 4] = ["type", "id", "parentId", "timestamp"];

fn strip_payload_keys_from_base<T: Serialize>(payload: &T, base: &mut EntryBase) {
    base.rest.shift_remove("type");
    if let Ok(Value::Object(fields)) = serde_json::to_value(payload) {
        for key in fields.keys() {
            base.rest.shift_remove(key);
        }
    }
}

fn strip_overlap_after_deserialize(entry: &mut FileEntry) {
    match entry {
        FileEntry::Header { header } => {
            header.rest.shift_remove("type");
        }
        FileEntry::Message { base, .. } => {
            base.rest.shift_remove("type");
            base.rest.shift_remove("message");
        }
        FileEntry::Custom { payload, base } => {
            for key in BASE_KEYS {
                payload.rest.shift_remove(key);
            }
            for key in ["type", "customType", "data"] {
                base.rest.shift_remove(key);
            }
            for key in payload.rest.keys() {
                base.rest.shift_remove(key);
            }
        }
        FileEntry::CustomMessage { payload, base } => {
            for key in BASE_KEYS {
                payload.rest.shift_remove(key);
            }
            for key in ["type", "customType", "content", "details", "display"] {
                base.rest.shift_remove(key);
            }
            for key in payload.rest.keys() {
                base.rest.shift_remove(key);
            }
        }
        FileEntry::ToolStarted { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::ToolProgress { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::ThinkingLevelChange { payload, base } => {
            strip_payload_keys_from_base(payload, base);
        }
        FileEntry::ServiceTierChange { payload, base } => {
            strip_payload_keys_from_base(payload, base);
        }
        FileEntry::ModelChange { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::Compaction { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::BranchSummary { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::ChildUsageAttributed { payload, base } => {
            strip_payload_keys_from_base(payload, base);
        }
        FileEntry::Label { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::SessionInfo { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::SessionState { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::GitState { payload, base } => strip_payload_keys_from_base(payload, base),
        FileEntry::Unknown { .. } => {}
    }
}

fn insert_base_fields(map: &mut JsonMap, base: &EntryBase) {
    map.insert("id".to_string(), Value::from(base.id.clone()));
    map.insert("parentId".to_string(), Value::from(base.parent_id.clone()));
    map.insert("timestamp".to_string(), Value::from(base.timestamp.clone()));
}

fn merge_rest(map: &mut JsonMap, rest: &JsonMap, skip: &[&str]) {
    for (key, value) in rest {
        if !skip.contains(&key.as_str()) {
            map.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

fn serialize_tagged_payload<T: Serialize, S: serde::Serializer>(
    tag: &str,
    payload: &T,
    base: &EntryBase,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = JsonMap::new();
    map.insert("type".to_string(), Value::String(tag.to_string()));
    let payload_value = serde_json::to_value(payload).map_err(serde::ser::Error::custom)?;
    if let Value::Object(fields) = payload_value {
        for (key, value) in fields {
            if !BASE_KEYS.contains(&key.as_str()) {
                map.entry(key).or_insert(value);
            }
        }
    }
    insert_base_fields(&mut map, base);
    merge_rest(&mut map, &base.rest, &[]);
    map.serialize(serializer)
}

fn serialize_header_entry<S: serde::Serializer>(
    header: &SessionHeader,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = JsonMap::new();
    map.insert("type".to_string(), Value::String("session".to_string()));
    if let Some(version) = header.version {
        map.insert("version".to_string(), Value::from(version));
    }
    map.insert("id".to_string(), Value::String(header.id.clone()));
    map.insert(
        "timestamp".to_string(),
        Value::String(header.timestamp.clone()),
    );
    map.insert("cwd".to_string(), Value::String(header.cwd.clone()));
    if let Some(parent_session) = &header.parent_session {
        map.insert(
            "parentSession".to_string(),
            Value::String(parent_session.clone()),
        );
    }
    if let Some(rlm_depth) = header.rlm_depth {
        map.insert("rlmDepth".to_string(), Value::from(rlm_depth));
    }
    if let Some(git) = &header.git {
        map.insert(
            "git".to_string(),
            serde_json::to_value(git).map_err(serde::ser::Error::custom)?,
        );
    }
    merge_rest(&mut map, &header.rest, &[]);
    map.serialize(serializer)
}

fn serialize_custom_entry<S: serde::Serializer>(
    payload: &CustomEntry,
    base: &EntryBase,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = JsonMap::new();
    map.insert("type".to_string(), Value::String("custom".to_string()));
    map.insert(
        "customType".to_string(),
        Value::String(payload.custom_type.clone()),
    );
    if let Some(data) = &payload.data {
        map.insert("data".to_string(), data.clone());
    }
    merge_rest(&mut map, &payload.rest, &BASE_KEYS);
    insert_base_fields(&mut map, base);
    merge_rest(&mut map, &base.rest, &[]);
    map.serialize(serializer)
}

fn serialize_custom_message_entry<S: serde::Serializer>(
    payload: &CustomMessageEntry,
    base: &EntryBase,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = JsonMap::new();
    map.insert(
        "type".to_string(),
        Value::String("custom_message".to_string()),
    );
    map.insert(
        "customType".to_string(),
        Value::String(payload.custom_type.clone()),
    );
    map.insert(
        "content".to_string(),
        serde_json::to_value(&payload.content).map_err(serde::ser::Error::custom)?,
    );
    if let Some(details) = &payload.details {
        map.insert("details".to_string(), details.clone());
    }
    map.insert("display".to_string(), Value::Bool(payload.display));
    merge_rest(&mut map, &payload.rest, &BASE_KEYS);
    insert_base_fields(&mut map, base);
    merge_rest(&mut map, &base.rest, &[]);
    map.serialize(serializer)
}

impl Serialize for FileEntry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            FileEntry::Header { header } => serialize_header_entry(header, serializer),
            FileEntry::Message { message, base } => {
                let mut map = JsonMap::new();
                map.insert("type".to_string(), Value::String("message".to_string()));
                map.insert(
                    "message".to_string(),
                    serde_json::to_value(message).map_err(serde::ser::Error::custom)?,
                );
                insert_base_fields(&mut map, base);
                merge_rest(&mut map, &base.rest, &[]);
                map.serialize(serializer)
            }
            FileEntry::Custom { payload, base } => {
                serialize_custom_entry(payload, base, serializer)
            }
            FileEntry::CustomMessage { payload, base } => {
                serialize_custom_message_entry(payload, base, serializer)
            }
            FileEntry::ToolStarted { payload, base } => {
                serialize_tagged_payload("tool_started", payload, base, serializer)
            }
            FileEntry::ToolProgress { payload, base } => {
                serialize_tagged_payload("tool_progress", payload, base, serializer)
            }
            FileEntry::ThinkingLevelChange { payload, base } => {
                serialize_tagged_payload("thinking_level_change", payload, base, serializer)
            }
            FileEntry::ServiceTierChange { payload, base } => {
                serialize_tagged_payload("service_tier_change", payload, base, serializer)
            }
            FileEntry::ModelChange { payload, base } => {
                serialize_tagged_payload("model_change", payload, base, serializer)
            }
            FileEntry::Compaction { payload, base } => {
                serialize_tagged_payload("compaction", payload, base, serializer)
            }
            FileEntry::BranchSummary { payload, base } => {
                serialize_tagged_payload("branch_summary", payload, base, serializer)
            }
            FileEntry::ChildUsageAttributed { payload, base } => {
                serialize_tagged_payload("child_usage_attributed", payload, base, serializer)
            }
            FileEntry::Label { payload, base } => {
                serialize_tagged_payload("label", payload, base, serializer)
            }
            FileEntry::SessionInfo { payload, base } => {
                serialize_tagged_payload("session_info", payload, base, serializer)
            }
            FileEntry::SessionState { payload, base } => {
                serialize_tagged_payload("session_state", payload, base, serializer)
            }
            FileEntry::GitState { payload, base } => {
                serialize_tagged_payload("git_state", payload, base, serializer)
            }
            FileEntry::Unknown { rest } => rest.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FileEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match KnownFileEntry::deserialize(&value) {
            Ok(entry) => {
                let mut entry = FileEntry::from(entry);
                strip_overlap_after_deserialize(&mut entry);
                Ok(entry)
            }
            Err(_) => match value {
                Value::Object(rest) => Ok(FileEntry::Unknown { rest }),
                other => Err(<D::Error as serde::de::Error>::custom(format!(
                    "session entry must be a JSON object, got {other}"
                ))),
            },
        }
    }
}

impl FileEntry {
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        let base = match self {
            FileEntry::Header { header } => return Some(&header.id),
            FileEntry::Unknown { rest } => {
                return rest.get("id").and_then(|v| v.as_str());
            }
            FileEntry::Message { base, .. }
            | FileEntry::ToolStarted { base, .. }
            | FileEntry::ToolProgress { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => base,
        };
        base.id.as_deref()
    }

    /// Parent entry id (None for the header / roots with no parent).
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        let base = match self {
            FileEntry::Header { .. } => return None,
            FileEntry::Unknown { rest } => {
                return rest.get("parentId").and_then(|v| v.as_str());
            }
            FileEntry::Message { base, .. }
            | FileEntry::ToolStarted { base, .. }
            | FileEntry::ToolProgress { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => Some(base),
        };
        base?.parent_id.as_deref()
    }

    /// ISO-8601 entry timestamp; empty string when absent (older v1 lines).
    #[must_use]
    pub fn timestamp(&self) -> &str {
        let base = match self {
            FileEntry::Header { header } => return header.timestamp.as_str(),
            FileEntry::Unknown { rest } => {
                return rest
                    .get("timestamp")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
            }
            FileEntry::Message { base, .. }
            | FileEntry::ToolStarted { base, .. }
            | FileEntry::ToolProgress { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => base,
        };
        base.timestamp.as_deref().unwrap_or_default()
    }
}

/// Fields shared by every non-header entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryBase {
    pub id: Option<String>,
    /// Parent entry id; null at the root of the session tree.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// ISO-8601 timestamp.
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(json: &str) -> FileEntry {
        serde_json::from_str(json).expect("deserialize entry")
    }

    fn assert_roundtrips(json: &str) {
        let original: Value = serde_json::from_str(json).unwrap();
        let out = serde_json::to_string(&entry(json)).expect("serialize entry");
        let reparsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(original, reparsed, "round trip changed the value: {out}");
    }

    #[test]
    fn unknown_entry_type_is_preserved_verbatim() {
        // Live shape from a daemon semantic-edge stream: must not fail the load.
        let json = r#"{"type":"request_started","request_id":"r","session_id":"s"}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(rest.get("request_id").and_then(Value::as_str), Some("r"));
        assert_roundtrips(json);
    }

    #[test]
    fn unknown_entry_keeps_tree_fields() {
        let json = r#"{"type":"future_kind","id":"f1","parentId":"p1","timestamp":"2026-01-01T00:00:00.000Z"}"#;
        let parsed = entry(json);
        assert_eq!(parsed.id(), Some("f1"));
        assert_eq!(parsed.parent_id(), Some("p1"));
        assert_eq!(parsed.timestamp(), "2026-01-01T00:00:00.000Z");
        assert_roundtrips(json);
    }

    #[test]
    fn malformed_known_entry_degrades_to_unknown_verbatim() {
        // A known tag with an invalid payload must not fail the whole load.
        let json = r#"{"type":"model_change","id":"m1","provider":123,"modelId":null}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(
            rest.get("type").and_then(Value::as_str),
            Some("model_change")
        );
        assert_roundtrips(json);
    }

    /// A custom row without a `timestamp` fills the clock through the
    /// internally tagged enum: the missing-field default applies on both
    /// parse paths the daemon uses (`from_value` at the injected-row seam,
    /// `from_str` for journal-shaped input).
    #[test]
    fn custom_rows_without_a_timestamp_fill_the_default_clock() {
        let row = serde_json::json!({
            "role": "custom",
            "customType": "heartbeat_prompt",
            "content": "[heartbeat] nudge",
            "display": true,
            "details": { "kind": "fire" },
        });
        let parses = [
            serde_json::from_value::<AgentMessage>(row.clone()),
            serde_json::from_str::<AgentMessage>(&row.to_string()),
        ];
        for parse in parses {
            let AgentMessage::Custom(custom) = parse.expect("the missing clock fills") else {
                panic!("the row parses as its custom variant");
            };
            assert!(custom.timestamp > 0, "the clock filled from now");
            assert_eq!(custom.custom_type, "heartbeat_prompt");
        }
        // A present clock survives parse and round trip untouched.
        let mut present = row;
        present["timestamp"] = serde_json::json!(1_700_000_000_123u64);
        let AgentMessage::Custom(custom) =
            serde_json::from_value::<AgentMessage>(present.clone()).expect("parses")
        else {
            panic!("the row parses as its custom variant");
        };
        assert_eq!(custom.timestamp, 1_700_000_000_123);
        let serialized = serde_json::to_value(AgentMessage::Custom(custom)).expect("serializes");
        assert_eq!(serialized, present, "the round trip is lossless");
    }

    #[test]
    fn session_header_rejects_ids_that_are_not_a_file_name() {
        let ids = [
            "019a0000-0000-7000-8000-000000000000",
            "../../outside",
            "/abs/outside",
            "a\\b",
            "C:outside",
            "..",
            ".",
            "",
        ];
        let parsed: Vec<bool> = ids
            .iter()
            .map(|id| {
                let line = serde_json::json!({
                    "type": "session", "version": 3, "id": id,
                    "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/w"
                })
                .to_string();
                matches!(entry(&line), FileEntry::Header { .. })
            })
            .collect();
        assert_eq!(
            parsed,
            [true, false, false, false, false, false, false, false]
        );
    }

    /// Recursive JSON deserializer that rejects any duplicate object key at any
    /// nesting depth (unlike `serde_json::Value`, which silently overwrites).
    struct NoDuplicateKeys;

    impl<'de> serde::de::DeserializeSeed<'de> for NoDuplicateKeys {
        type Value = ();

        fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = ();

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value without duplicate object keys")
                }

                fn visit_bool<E>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<(), A::Error> {
                    while seq.next_element_seed(NoDuplicateKeys)?.is_some() {}
                    Ok(())
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<(), A::Error> {
                    let mut seen = std::collections::HashSet::<String>::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if !seen.insert(key.clone()) {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate JSON key: {key}"
                            )));
                        }
                        map.next_value_seed(NoDuplicateKeys)?;
                    }
                    Ok(())
                }
            }
            deserializer.deserialize_any(Visitor)
        }
    }

    fn assert_no_duplicate_keys(json: &str) {
        let mut de = serde_json::Deserializer::from_str(json);
        serde::de::DeserializeSeed::deserialize(NoDuplicateKeys, &mut de)
            .unwrap_or_else(|err| panic!("serialized JSON has duplicate keys ({err}): {json}"));
    }

    #[test]
    fn every_file_entry_variant_roundtrips_without_duplicate_json_keys() {
        let samples = [
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/w","extraHeader":1}"#,
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"hi","timestamp":1},"extraMsg":true}"#,
            r#"{"type":"tool_started","id":"ts1","parentId":"m1","timestamp":"2026-01-01T00:00:02Z","toolCallId":"c1","toolName":"python_repl","args":{"code":"1"},"extra":1}"#,
            r#"{"type":"tool_progress","id":"tp1","parentId":"ts1","timestamp":"2026-01-01T00:00:03Z","toolCallId":"c1","toolName":"python_repl","elapsedMs":500,"extra":2}"#,
            r#"{"type":"thinking_level_change","id":"tl1","parentId":"tp1","timestamp":"2026-01-01T00:00:04Z","thinkingLevel":"high","extra":3}"#,
            r#"{"type":"service_tier_change","id":"st1","parentId":"tl1","timestamp":"2026-01-01T00:00:05Z","serviceTier":null,"extra":4}"#,
            r#"{"type":"model_change","id":"mc1","parentId":"st1","timestamp":"2026-01-01T00:00:06Z","provider":"openai","modelId":"gpt-5","extra":5}"#,
            r#"{"type":"compaction","id":"cp1","parentId":"mc1","timestamp":"2026-01-01T00:00:07Z","summary":"sum","firstKeptEntryId":"m1","tokensBefore":1000,"extra":6}"#,
            r#"{"type":"branch_summary","id":"bs1","parentId":"cp1","timestamp":"2026-01-01T00:00:08Z","fromId":"m1","summary":"bsum","extra":7}"#,
            r#"{"type":"custom","id":"cu1","parentId":"bs1","timestamp":"2026-01-01T00:00:09Z","customType":"my_custom","data":{"k":"v"},"extraCustom":"kept"}"#,
            r#"{"type":"child_usage_attributed","id":"ca1","parentId":"cu1","timestamp":"2026-01-01T00:00:10Z","targetId":"m1","childUsage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"aggregateUsage":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"extra":8}"#,
            r#"{"type":"label","id":"lb1","parentId":"ca1","timestamp":"2026-01-01T00:00:11Z","targetId":"m1","label":"good","extra":9}"#,
            r#"{"type":"session_info","id":"si1","parentId":"lb1","timestamp":"2026-01-01T00:00:12Z","name":"my-session","extra":10}"#,
            r#"{"type":"session_state","id":"ss1","parentId":"si1","timestamp":"2026-01-01T00:00:13Z","state":{"status":"active"},"extra":11}"#,
            r#"{"type":"git_state","id":"gs1","parentId":"ss1","timestamp":"2026-01-01T00:00:14Z","git":{"branch":"main"},"extra":12}"#,
            r#"{"type":"custom_message","id":"cm1","parentId":"gs1","timestamp":"2026-01-01T00:00:15Z","customType":"note","content":"hello","display":true,"extraCm":"kept2"}"#,
            r#"{"type":"request_started","id":"u1","parentId":"cm1","timestamp":"2026-01-01T00:00:16Z","request_id":"r1","session_id":"s1"}"#,
        ];
        for json in samples {
            let parsed = entry(json);
            let out = serde_json::to_string(&parsed).expect("serialize entry");
            assert_no_duplicate_keys(&out);
            let original: Value = serde_json::from_str(json).unwrap();
            let reparsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(original, reparsed, "round trip mismatch: {out}");
        }
    }

    #[test]
    fn manual_overlapping_rest_keys_never_emit_duplicates_or_shadow_explicit_fields() {
        let mut payload_rest = JsonMap::new();
        payload_rest.insert("type".to_string(), Value::String("spoofed".to_string()));
        payload_rest.insert("id".to_string(), Value::String("stale-id".to_string()));
        payload_rest.insert(
            "customType".to_string(),
            Value::String("spoofed-type".to_string()),
        );
        payload_rest.insert("extraA".to_string(), Value::from(1));

        let mut base_rest = JsonMap::new();
        base_rest.insert("customType".to_string(), Value::String("dup".to_string()));
        base_rest.insert("extraA".to_string(), Value::from(999));
        base_rest.insert("extraB".to_string(), Value::from(2));

        let entry = FileEntry::Custom {
            payload: CustomEntry {
                custom_type: "real_custom".to_string(),
                data: Some(serde_json::json!({ "ok": true })),
                rest: payload_rest,
            },
            base: EntryBase {
                id: Some("real-id".to_string()),
                parent_id: Some("p0".to_string()),
                timestamp: Some("2026-01-01T00:00:00Z".to_string()),
                rest: base_rest,
            },
        };
        let out = serde_json::to_string(&entry).expect("serialize");
        assert_no_duplicate_keys(&out);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["type"], "custom");
        assert_eq!(parsed["id"], "real-id");
        assert_eq!(parsed["customType"], "real_custom");
        assert_eq!(parsed["extraA"], 1);
        assert_eq!(parsed["extraB"], 2);
    }
}
