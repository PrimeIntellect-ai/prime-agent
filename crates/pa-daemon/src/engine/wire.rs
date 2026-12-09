//! The engine wire types: the prompt records, the event stream shape, the
//! goal-continuation + bash-notice plumbing, the RLM session identity, and
//! the compaction/branch-summary/side-question records.
use super::{json, json_round_trip, Arc, SideQuestionTurn, Value};

/// One user prompt accepted by the engine.
#[derive(Debug, Clone)]
pub struct PromptRequest {
    pub message: String,
    /// Images attached to the prompt (base64 payload plus mime type),
    /// admitted as multimodal content after the text block.
    pub images: Vec<pa_agent::types::ImageContent>,
    pub source: String,
    pub agent_message_id: Option<String>,
    /// An injected custom row (wire `role: "custom"`) that replaces the
    /// accepted user message for this turn: the row persists and renders,
    /// the model runs on `message`.
    pub custom_message: Option<Value>,
    /// Co-delivered user rows of a batched turn: each row is accepted
    /// (persisted and rendered) in order ahead of the model turn, and the
    /// loop context carries every row as one `agent.prompt` message list.
    pub batch: Vec<PromptBatchRow>,
}

/// One co-delivered user row of a batched prompt request.
#[derive(Debug, Clone)]
pub struct PromptBatchRow {
    pub text: String,
    pub images: Vec<pa_agent::types::ImageContent>,
}

/// The saved session context read off a session's already-loaded entries:
/// the `(provider, model)` the file pins, and the thinking level only
/// when the file carries a `thinking_level_change` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSessionContext {
    pub(crate) model: Option<(String, String)>,
    pub(crate) thinking: Option<pa_types::ai::ModelThinkingLevel>,
}

/// Explicit model selection from a session's create config (the wire
/// `provider`/`model`/`apiKey`/`thinking` fields). `None` fields keep the
/// engine's current selection.
#[derive(Debug, Clone, Default)]
pub struct EngineModelSelection {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    /// The requested thinking level (`--thinking` on the wire). The engine
    /// resolves the effective level against the model's supported levels.
    pub thinking: Option<pa_types::ai::ModelThinkingLevel>,
}

/// Events an engine emits for one prompt, in order. The worker translates these
/// into protocol events and session-store writes. Returning `false` from the
/// emit callback cancels the prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// A session model transition: the worker owns the durable `model_change`
    /// row; this internal event adds no client-facing protocol frame.
    ModelChange(pa_types::session::ModelChangeEntry),
    /// The user message that was accepted (recorded into the session store).
    UserMessage(Value),
    /// An assistant message update (streaming): the loop's shared
    /// [`AssistantSnapshot`] plus the provider stream event that produced it.
    AssistantUpdate {
        message: AssistantSnapshot,
        stream_event: Option<Value>,
    },
    /// The final assistant message (recorded into the session store).
    AssistantMessage(Value),
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        partial_result: Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        result: Value,
        is_error: bool,
    },
    ToolResultMessage(Value),
    TurnStart,
    TurnEnd {
        message: Value,
        tool_results: Vec<Value>,
    },
    AgentStart,
    AgentEnd {
        messages: Vec<Value>,
        /// Immutable cancellation outcome from the loop producer.
        aborted: bool,
    },
    CustomMessage(Value),
    CompactionStart {
        event: Value,
    },
    Compaction {
        entry: Value,
        event: Value,
    },
    Done(std::result::Result<(), String>),
    DoneAborted,
    GoalUpdate {
        goal: Value,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
        reason: pa_core::session_engine::auto_retry::RetryStartReason,
    },
    AutoRetryEnd {
        aborted: bool,
        success: bool,
        attempt: u32,
        final_error: Option<String>,
        restored_model: Option<String>,
    },
    RefineComplete {
        result: Value,
    },
    RefineFailed {
        error: String,
        source: pa_core::session_engine::refine::RefinementSource,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AssistantSnapshot {
    Wire(Value),
    Loop(Arc<pa_agent::types::AgentMessage>),
}

impl AssistantSnapshot {
    pub(crate) fn into_wire(self) -> Option<Value> {
        match self {
            Self::Wire(value) => Some(value),
            Self::Loop(message) => session_wire_value(&message),
        }
    }
}

pub(crate) fn session_wire_value(agent_message: &pa_agent::types::AgentMessage) -> Option<Value> {
    use pa_agent::types::Message as LoopMessage;
    let session_message = match agent_message {
        pa_agent::types::AgentMessage::Standard(LoopMessage::User(user)) => {
            pa_types::session::AgentMessage::User(json_round_trip(user)?)
        }
        pa_agent::types::AgentMessage::Standard(LoopMessage::Assistant(assistant)) => {
            pa_types::session::AgentMessage::Assistant(json_round_trip(assistant)?)
        }
        pa_agent::types::AgentMessage::Standard(LoopMessage::ToolResult(tool_result)) => {
            pa_types::session::AgentMessage::ToolResult(json_round_trip(tool_result)?)
        }
        pa_agent::types::AgentMessage::Custom(custom) => {
            let mut value = custom.payload.clone();
            let object = value.as_object_mut()?;
            object
                .entry("role".to_string())
                .or_insert_with(|| Value::String(custom.role.clone()));
            return Some(value);
        }
    };
    serde_json::to_value(&session_message).ok()
}

#[derive(Debug, Clone)]
pub struct GoalContinuation {
    pub request: PromptRequest,
    pub goal_update: Option<Value>,
    pub pending_handle: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Debug, Clone)]
pub enum GoalTurnEndWork {
    BudgetLimitSteer(GoalContinuation),
    Continuation(GoalContinuation),
}

pub type SessionInputProbe = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

pub use pa_core::session_engine::bash_notices::{
    BashConsumedNotice, BashConsumedSink, KernelNotice, KernelNoticeSink,
};

pub type GoalAdmissionSink = std::sync::Arc<dyn Fn(GoalTurnEndWork) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct RlmSessionIdentity {
    pub rlm_depth: u32,
    pub rlm_max_depth: Option<u32>,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub thinking: Option<String>,
    /// Verification seam: children of this session spawn with a scripted
    /// engine file. Product sessions carry `None`.
    pub child_script: Option<String>,
    /// The session's semantic-edge spawn origin (TS
    /// `semanticParentSessionId` + `semanticSpawnedByRequestId`, carried
    /// by a subagent create): `Some` only for a create whose runtime
    /// metadata declares `kind: "subagent"` — a resumed saved subagent
    /// file is a top-level runtime and spawns no edge, and a replacement
    /// runtime has none.
    pub semantic_spawn: Option<SemanticSpawnOrigin>,
    /// The create's runtime metadata carries a factory run tag: the
    /// session runs one factory state.
    pub factory_child: bool,
    /// The factory state's output contract from the create's runtime
    /// metadata (`factoryContract`): the child's `factory.emit` checks
    /// against it.
    pub factory_contract: Option<serde_json::Value>,
    /// The create's runtime metadata kind is `refine`: the session is a
    /// refinement child.
    pub refine_child: bool,
}

/// A created session's semantic-edge provenance (TS
/// `semanticParentSessionId`/`semanticSpawnedByRequestId`): the parent's
/// durable session id and the request whose turn spawned this child.
#[derive(Debug, Clone)]
pub struct SemanticSpawnOrigin {
    pub parent_session_id: Option<String>,
    pub spawned_by_request_id: Option<String>,
}

/// The resource snapshot for a session without a resource surface (the TS
/// loader shape over empty lists): every category present, every list
/// empty.
#[must_use]
pub fn empty_resource_snapshot() -> Value {
    json!({
        "contextFiles": [],
        "skills": [],
        "prompts": [],
        "themes": [],
        "diagnostics": {
            "skills": [],
            "prompts": [],
            "themes": [],
        },
    })
}

#[derive(Debug, Clone)]
pub struct CompactionRequest {
    pub custom_instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactionRun {
    pub result: Value,
    pub usage: Option<Value>,
    pub entry: Value,
    pub ipython_state: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CompactionOutcome {
    Compacted { run: Box<CompactionRun> },
    Skipped { message: String },
    Aborted,
    Failed { error: String },
}

#[derive(Debug, Clone)]
pub struct BranchSummaryRequest {
    pub entries: Vec<pa_types::session::FileEntry>,
    pub custom_instructions: Option<String>,
    pub replace_instructions: bool,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BranchSummaryRun {
    pub summary: String,
    pub usage: Option<Value>,
    pub details: Option<Value>,
    pub model: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BranchSummaryOutcome {
    Complete { run: BranchSummaryRun },
    Aborted,
    Failed { error: String },
}

#[derive(Debug, Clone)]
pub struct SideQuestionRequest {
    pub side_question_id: String,
    pub question: String,
    pub previous_turns: Vec<SideQuestionTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideQuestionOutcome {
    Complete { answer: String },
    Aborted { answer: String },
    Failed { answer: String, error: String },
}

pub const SIDE_QUESTION_STATUS_RUNNING: &str = "running";
pub const SIDE_QUESTION_STATUS_COMPLETE: &str = "complete";
pub const SIDE_QUESTION_STATUS_CANCELLED: &str = "cancelled";
pub const SIDE_QUESTION_STATUS_ERROR: &str = "error";

#[must_use]
pub fn side_question_event_value(
    request: &SideQuestionRequest,
    answer: &str,
    status: &str,
    error_message: Option<&str>,
) -> Value {
    let mut event = json!({
        "id": request.side_question_id,
        "question": request.question,
        "answer": answer,
        "status": status,
    });
    if let Some(error_message) = error_message {
        event["errorMessage"] = json!(error_message);
    }
    event
}

impl SideQuestionOutcome {
    #[must_use]
    pub fn status_str(&self) -> &'static str {
        match self {
            SideQuestionOutcome::Complete { .. } => SIDE_QUESTION_STATUS_COMPLETE,
            SideQuestionOutcome::Aborted { .. } => SIDE_QUESTION_STATUS_CANCELLED,
            SideQuestionOutcome::Failed { .. } => SIDE_QUESTION_STATUS_ERROR,
        }
    }

    #[must_use]
    pub fn answer(&self) -> &str {
        match self {
            SideQuestionOutcome::Complete { answer }
            | SideQuestionOutcome::Aborted { answer }
            | SideQuestionOutcome::Failed { answer, .. } => answer,
        }
    }

    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        match self {
            SideQuestionOutcome::Failed { error, .. } => Some(error.as_str()),
            _ => None,
        }
    }
}
