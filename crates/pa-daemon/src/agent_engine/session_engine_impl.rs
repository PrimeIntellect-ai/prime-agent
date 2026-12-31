//! The `SessionEngine` trait impl for [`AgentSessionEngine`]: the
//! worker-facing engine contract - model and goal config surfaces, the
//! turn state machine, and the export/telemetry reads.

use super::{
    artifact_reference, json, map_thinking_level, AgentSessionEngine, Arc, BranchSummaryOutcome,
    BranchSummaryRequest, BranchSummaryRun, CompactionOutcome, CompactionRequest, CompactionRun,
    EngineEvent, EngineModelSelection, GoalWakeKind, ParentIdentity, PromptContextBoundary,
    PromptRequest, ProviderTarget, SessionEngine, SideQuestionOutcome, SideQuestionRequest,
    TurnPrompt, Value, DEFAULT_RLM_MAX_DEPTH,
};

mod branching;
mod children;
mod controls;
mod models;
mod prompt;
mod resources;

use branching::branching;
use children::{children, collect_and_fold_semantic_edges, resolve_session_subagent_effort};
use controls::controls;
use models::{model_metadata_value, models, thinking_level_names};
pub(crate) use prompt::injected_custom_parse_failed_log_line;
use prompt::prompt;
use resources::resources;

// The trait has one impl; these groups expand its unchanged methods here.
// rustfmt skips macro bodies containing `json!`, so those bodies stay manually aligned.
impl SessionEngine for AgentSessionEngine {
    controls!();
    models!();
    branching!();
    prompt!();
    children!();
    resources!();
}

#[cfg(test)]
mod tests;
