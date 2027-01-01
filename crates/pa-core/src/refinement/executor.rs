//! The refinement executor: plan a refinement (rollback or LLM pass), re-read the harness store,
//! apply the proposal, and record the result.

use super::planner::{
    apply_refinement_proposal, parse_proposal, refinement_request, rollback_proposal, ApplyOptions,
    RefinementProposal, AUTO_REFINE_REVIEW_MAX_OUTPUT_TOKENS, AUTO_REFINE_REVIEW_SYSTEM_PROMPT,
    REFINEMENT_MAX_OUTPUT_TOKENS, REFINEMENT_SYSTEM_PROMPT,
};
use super::{
    infer_refinement_result_scope, merge_refinement_history, HarnessScope, HarnessState,
    RefinementKind, RefinementResult, REFINEMENT_KINDS,
};
use pa_types::ai::{AssistantMessage, StopReason};
use pa_types::session::AgentMessage;

#[derive(Debug, Default, Clone)]
pub struct RefineOptions {
    pub global: bool,
    pub instructions: Option<String>,
    pub rollback_id: Option<String>,
}

/// A planned refinement awaiting application.
pub struct RefinementPlan {
    pub proposal: RefinementProposal,
    pub id: String,
    pub rollback_of: Option<String>,
    pub rollback_scope: Option<HarnessScope>,
}

/// Mint a refinement id in the canonical `refine_<timestamp>` format.
pub fn generate_refinement_id() -> String {
    let iso = crate::session::manager::format_iso_now();
    let digits: String = iso.chars().filter(char::is_ascii_digit).collect();
    format!("refine_{}", &digits[..digits.len().min(17)])
}

/// Harness overview section for the refine prompt (per-kind, 40-entry cap,
/// 240-char content/ref/args snippets).
const OVERVIEW_PREVIEW_MAX_CHARS: usize = 240;
const OVERVIEW_MAX_ENTRIES_PER_KIND: usize = 40;
const EDITABLE_FULL_ENTRIES_MAX_BYTES: usize = 32_000;

fn format_preview(preview_source: &str, total_chars: usize) -> String {
    if preview_source.chars().count() <= OVERVIEW_PREVIEW_MAX_CHARS
        && total_chars <= OVERVIEW_PREVIEW_MAX_CHARS
    {
        return preview_source.to_string();
    }
    let head: String = preview_source
        .chars()
        .take(OVERVIEW_PREVIEW_MAX_CHARS)
        .collect();
    format!("{head}...[truncated, {total_chars} chars total]")
}

fn entry_has_structured_fields(kind: RefinementKind) -> bool {
    matches!(kind, RefinementKind::Skill | RefinementKind::Factory)
}

fn entry_is_truncated_in_overview(entry: &super::HarnessEntry) -> bool {
    if entry.content.chars().count() > OVERVIEW_PREVIEW_MAX_CHARS {
        return true;
    }
    if entry_has_structured_fields(entry.kind) {
        if !entry.arguments.is_empty() {
            let serialized = serde_json::to_string(&entry.arguments).unwrap_or_default();
            if serialized.chars().count() > OVERVIEW_PREVIEW_MAX_CHARS {
                return true;
            }
        }
        if !entry.reference.is_empty() {
            let serialized = serde_json::to_string(&entry.reference).unwrap_or_default();
            if serialized.chars().count() > OVERVIEW_PREVIEW_MAX_CHARS {
                return true;
            }
        }
    }
    false
}

fn editable_entries_budget_bytes(context_window: u64) -> usize {
    // Keep full-entry expansion bounded well inside small model context windows
    // (approx 1/4 of context window in bytes, capped at 32 KiB) so output +
    // conversation headroom always remain available.
    let window_share = usize::try_from(context_window / 4).unwrap_or(usize::MAX);
    window_share.min(EDITABLE_FULL_ENTRIES_MAX_BYTES)
}

fn editable_entries_for_prompt(
    state: &HarnessState,
    requested_scope: HarnessScope,
    budget_bytes: usize,
) -> Option<String> {
    if budget_bytes == 0 {
        return None;
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut unshown_omitted = 0usize;
    let push_within =
        |blocks: &mut Vec<String>, used_bytes: &mut usize, limit: usize, block: String| -> bool {
            let sep = if blocks.is_empty() { 0 } else { 2 };
            let needed = sep + block.len();
            if *used_bytes + needed <= limit {
                *used_bytes += needed;
                blocks.push(block);
                true
            } else {
                false
            }
        };
    for kind in REFINEMENT_KINDS {
        let Some(records) = state.entries.get(&kind_value(kind)) else {
            continue;
        };
        let mut eligible = records.values().filter(|entry| {
            let scope = entry.scope.unwrap_or(HarnessScope::Global);
            scope == requested_scope && entry_is_truncated_in_overview(entry)
        });
        for entry in eligible.by_ref().take(OVERVIEW_MAX_ENTRIES_PER_KIND) {
            let mut block = format!(
                "### [{kind}:{}] {} (path={}, v{})\n{}",
                entry.id, entry.title, entry.path, entry.version, entry.content
            );
            if !entry.reference.is_empty() {
                let serialized = serde_json::to_string(&entry.reference).unwrap_or_default();
                block.push_str("\nreference=");
                block.push_str(&serialized);
            }
            if !entry.arguments.is_empty() {
                let serialized = serde_json::to_string(&entry.arguments).unwrap_or_default();
                block.push_str("\narguments=");
                block.push_str(&serialized);
            }
            if !push_within(&mut blocks, &mut used_bytes, budget_bytes, block) {
                let notice = format!(
                    "### [{kind}:{}] {} (path={}, v{}) [omitted: {} chars exceeds prompt budget; inspect full entry via rlm.get_harness_state(...) before updating]",
                    entry.id,
                    entry.title,
                    entry.path,
                    entry.version,
                    entry.content.chars().count()
                );
                if !push_within(&mut blocks, &mut used_bytes, budget_bytes, notice) {
                    unshown_omitted += 1;
                }
            }
        }
        unshown_omitted += eligible.count();
    }
    while unshown_omitted > 0 {
        let summary = format!(
            "+{unshown_omitted} more truncated editable entries omitted for prompt budget; inspect via rlm.get_harness_state(...) before updating"
        );
        if push_within(&mut blocks, &mut used_bytes, budget_bytes, summary) {
            break;
        }
        let Some(removed) = blocks.pop() else {
            break;
        };
        let sep = if blocks.is_empty() { 0 } else { 2 };
        used_bytes = used_bytes.saturating_sub(removed.len() + sep);
        unshown_omitted += 1;
    }
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

#[must_use]
pub fn overview_for_prompt(state: &HarnessState) -> String {
    let mut lines: Vec<String> = Vec::new();
    for kind in REFINEMENT_KINDS {
        let entries: Vec<&super::HarnessEntry> = state
            .entries
            .get(&kind_value(kind))
            .map(|records| records.values().collect())
            .unwrap_or_default();
        lines.push(format!("{kind}: {}", entries.len()));
        for entry in entries.iter().take(OVERVIEW_MAX_ENTRIES_PER_KIND) {
            let orig_chars = entry.content.chars().count();
            let normalized: String = entry
                .content
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let content = format_preview(&normalized, orig_chars);
            let arguments_text =
                if entry_has_structured_fields(entry.kind) && !entry.arguments.is_empty() {
                    let serialized = serde_json::to_string(&entry.arguments).unwrap_or_default();
                    let preview = format_preview(&serialized, serialized.chars().count());
                    format!(" args={preview}")
                } else {
                    String::new()
                };
            let reference_text =
                if entry_has_structured_fields(entry.kind) && !entry.reference.is_empty() {
                    let serialized = serde_json::to_string(&entry.reference).unwrap_or_default();
                    let preview = format_preview(&serialized, serialized.chars().count());
                    format!(" ref={preview}")
                } else {
                    String::new()
                };
            let scope = match entry.scope {
                Some(HarnessScope::Local) => "local",
                _ => "global",
            };
            lines.push(format!(
                "- [{scope}:{}] {} ({}, v{}){}{}: {content}",
                entry.id, entry.title, entry.path, entry.version, reference_text, arguments_text
            ));
        }
        let overflow = entries.len().saturating_sub(OVERVIEW_MAX_ENTRIES_PER_KIND);
        if overflow > 0 {
            lines.push(format!("- +{overflow} more {kind} entries"));
        }
    }
    lines.join("\n")
}

#[must_use]
pub fn history_for_prompt(history: &[RefinementResult]) -> String {
    if history.is_empty() {
        return "No prior refinement history.".to_string();
    }
    history
        .iter()
        .rev()
        .take(20)
        .rev()
        .map(|item| {
            let edits = item
                .applied_edits
                .iter()
                .map(|edit| {
                    format!(
                        "{} {} {}:{}",
                        if edit.applied { "applied" } else { "failed" },
                        action_name(edit.action),
                        kind_name(edit.kind),
                        edit.id
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let rollback = item
                .rollback_of
                .as_ref()
                .map(|id| format!(" rollbackOf={id}"))
                .unwrap_or_default();
            format!(
                "[{}]{} {}\n{edits}\nExpected outcome: {}",
                item.id, rollback, item.summary, item.expected_outcome
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Model-call seam (test seam over pa-ai completion): takes the request
/// model (output budget pre-clamped), the call's system prompt, and the
/// user prompt; returns the reply text.
pub type RefinerFn = Box<
    dyn FnOnce(
            pa_types::ai::Model,
            &'static str,
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<AssistantMessage>> + Send>,
        > + Send,
>;

#[must_use]
pub fn merge_refinement_result_history(
    global: &[RefinementResult],
    session: &[RefinementResult],
) -> Vec<RefinementResult> {
    merge_refinement_history(global, session)
}

fn action_name(action: super::RefinementAction) -> &'static str {
    match action {
        super::RefinementAction::Create => "create",
        super::RefinementAction::Update => "update",
        super::RefinementAction::Delete => "delete",
    }
}

fn kind_name(kind: RefinementKind) -> &'static str {
    match kind {
        RefinementKind::Prompt => "prompt",
        RefinementKind::Memory => "memory",
        RefinementKind::Skill => "skill",
        RefinementKind::Subagent => "subagent",
        RefinementKind::Factory => "factory",
    }
}

fn kind_value(name: &str) -> RefinementKind {
    match name {
        "prompt" => RefinementKind::Prompt,
        "memory" => RefinementKind::Memory,
        "skill" => RefinementKind::Skill,
        "factory" => RefinementKind::Factory,
        _ => RefinementKind::Subagent,
    }
}

/// Serialize the conversation for the refine prompt, tail-capped.
///
/// A reverse walk serializes only the trailing messages that can fit in
/// `cap` chars (plus any overrun from the first kept message), then trims
/// the joined output to the tail's last `cap` chars. The forward pre-scan
/// resolves per-message tool-call indices so the output matches the
/// forward `serialize_conversation(messages)` truncated at the same tail.
fn conversation_text(messages: &[AgentMessage], cap: usize) -> String {
    use std::collections::HashMap;
    // Pre-scan forward to resolve each message's tool-call context so the
    // reverse serializer reproduces the forward walk's indices locally.
    let mut prefix_tool_call_count: Vec<usize> = Vec::with_capacity(messages.len() + 1);
    prefix_tool_call_count.push(0);
    let mut resolved_result_index: Vec<Option<usize>> = Vec::with_capacity(messages.len());
    let mut call_id_to_index: HashMap<String, usize> = HashMap::new();
    let mut running_count: usize = 0;
    for message in messages {
        match message {
            AgentMessage::Assistant(assistant) => {
                for block in &assistant.content {
                    if let pa_types::ai::AssistantContentBlock::ToolCall(call) = block {
                        running_count += 1;
                        call_id_to_index.insert(call.id.clone(), running_count);
                    }
                }
                resolved_result_index.push(None);
            }
            AgentMessage::ToolResult(result) => {
                resolved_result_index.push(call_id_to_index.get(&result.tool_call_id).copied());
            }
            _ => resolved_result_index.push(None),
        }
        prefix_tool_call_count.push(running_count);
    }
    // The pre-built map is no longer needed; drop it before the reverse walk.
    drop(call_id_to_index);

    // Reverse walk serializing each message's parts into a buffer (newest
    // first). The accumulated character count stops the walk as soon as
    // enough tail content has been produced to cover `cap`.
    let mut tail_parts_reversed: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;
    for (index, message) in messages.iter().enumerate().rev() {
        let mut parts: Vec<String> = Vec::new();
        let mut local_indices: HashMap<String, usize> = HashMap::new();
        if let (AgentMessage::ToolResult(result), Some(resolved)) =
            (message, resolved_result_index[index])
        {
            local_indices.insert(result.tool_call_id.clone(), resolved);
        }
        let mut local_count = prefix_tool_call_count[index];
        crate::session_engine::compaction_utils::append_message_parts(
            message,
            &mut parts,
            &mut local_indices,
            &mut local_count,
        );
        for part in parts.into_iter().rev() {
            if !tail_parts_reversed.is_empty() {
                total_chars = total_chars.saturating_add(2); // "\n\n"
            }
            total_chars = total_chars.saturating_add(part.chars().count());
            tail_parts_reversed.push(part);
            if total_chars >= cap {
                break;
            }
        }
        if total_chars >= cap {
            break;
        }
    }
    tail_parts_reversed.reverse();
    let joined = tail_parts_reversed.join("\n\n");
    let joined_chars = joined.chars().count();
    if joined_chars <= cap {
        return joined;
    }
    let drop_prefix = joined_chars - cap;
    let byte_start = joined
        .char_indices()
        .nth(drop_prefix)
        .map_or(joined.len(), |(byte, _)| byte);
    joined[byte_start..].to_string()
}

/// Produce a refinement proposal (rollback, or the LLM pass) without mutating
/// any harness state. Callers re-read the harness file before applying because
/// the LLM call can take many seconds.
///
/// # Errors
///
/// Error on an unknown rollback id, a failed request build or LLM call, or an unparseable reply.
pub async fn plan_refinement(
    messages: &[AgentMessage],
    state: &HarnessState,
    history: &[RefinementResult],
    model: &pa_types::ai::Model,
    options: &RefineOptions,
    refine_call: RefinerFn,
) -> anyhow::Result<RefinementPlan> {
    let id = generate_refinement_id();
    if let Some(rollback_id) = &options.rollback_id {
        let Some(target) = history.iter().find(|item| &item.id == rollback_id) else {
            anyhow::bail!("Refinement {rollback_id} not found");
        };
        let fallback_scope = if options.global {
            HarnessScope::Global
        } else {
            HarnessScope::Local
        };
        return Ok(RefinementPlan {
            proposal: rollback_proposal(target),
            id,
            rollback_of: Some(target.id.clone()),
            rollback_scope: Some(infer_refinement_result_scope(target).unwrap_or(fallback_scope)),
        });
    }

    let request = planner_request(messages, state, history, model, options)?;
    let max_tokens = request.model.max_tokens;
    let reply = refine_call(request.model, REFINEMENT_SYSTEM_PROMPT, request.user_prompt).await?;
    Ok(RefinementPlan {
        proposal: planner_reply_proposal(&reply, max_tokens)?,
        id,
        rollback_of: None,
        rollback_scope: None,
    })
}

/// One planning request: the model with its output budget clamped to the
/// window, and the user prompt sent with [`REFINEMENT_SYSTEM_PROMPT`].
pub struct PlannerRequest {
    pub model: pa_types::ai::Model,
    pub user_prompt: String,
}

/// Build the planning request for a model pass (the caller sends it in
/// process or through the refinement child).
///
/// # Errors
///
/// Error when the request cannot fit the model's context window.
pub fn planner_request(
    messages: &[AgentMessage],
    state: &HarnessState,
    history: &[RefinementResult],
    model: &pa_types::ai::Model,
    options: &RefineOptions,
) -> anyhow::Result<PlannerRequest> {
    let conversation_text = conversation_text(messages, 80_000);
    let scope_instruction = if options.global {
        "Requested refinement scope: global. Only propose stable cross-session continual harness edits, durable user preferences, reusable skills/subagents, or explicitly project-qualified facts that should affect future Prime Agent sessions. Do not persist session-only progress, temporary blockers, or current-run coordination globally."
    } else {
        "Requested refinement scope: local. Prefer local continual harness edits for current task progress, temporary blockers, current-run coordination, and project facts that are not clearly reusable across Prime Agent sessions. Global entries in the overview are read-only context: do not propose update or delete edits for them; create a local entry instead if an override is needed."
    };
    let build_prompt = |conversation: &str| -> String {
        let requested_scope = if options.global {
            HarnessScope::Global
        } else {
            HarnessScope::Local
        };
        let mut sections = vec![format!(
            "<current_harness_state>\n{}\n</current_harness_state>",
            overview_for_prompt(state)
        )];
        if let Some(full_entries) = editable_entries_for_prompt(
            state,
            requested_scope,
            editable_entries_budget_bytes(model.context_window),
        ) {
            sections.push(format!(
                "<editable_harness_entries_full>\n{full_entries}\n</editable_harness_entries_full>"
            ));
        }
        sections.push(format!(
            "<refinement_history>\n{}\n</refinement_history>",
            history_for_prompt(history)
        ));
        sections.push(format!("<conversation>\n{conversation}\n</conversation>"));
        sections.push(format!(
            "<scope_policy>\n{scope_instruction}\nAn `update` replaces an entry's entire `content` (and `reference`/`arguments`). Never propose an `update` from a truncated overview snippet alone: use the full entry in `<editable_harness_entries_full>` or inspect it via `rlm.get_harness_state(...)` first.\n</scope_policy>"
        ));
        if let Some(instructions) = &options.instructions {
            sections.push(format!(
                "<user_refine_instructions>\n{instructions}\n</user_refine_instructions>"
            ));
        }
        sections.push(
            "Return only JSON edits. If no useful edit is justified, return an empty edits array with a rationale."
                .to_string(),
        );
        sections.join("\n\n")
    };
    let (request_max_tokens, user_prompt) = refinement_request(
        model,
        super::planner::REFINEMENT_SYSTEM_PROMPT,
        &conversation_text,
        &build_prompt,
        REFINEMENT_MAX_OUTPUT_TOKENS,
    )?;
    let mut request_model = model.clone();
    request_model.max_tokens = request_max_tokens.min(REFINEMENT_MAX_OUTPUT_TOKENS);

    Ok(PlannerRequest {
        model: request_model,
        user_prompt,
    })
}

/// The proposal in a planning reply: a reply cut off at its output limit or
/// failed by the provider is an error that says so, never parsed as JSON.
///
/// # Errors
///
/// Error on a `Length` or `Error` stop, or an unparseable reply.
pub fn planner_reply_proposal(
    reply: &AssistantMessage,
    max_tokens: u64,
) -> anyhow::Result<RefinementProposal> {
    let text = reply_text(reply, max_tokens, "Refinement failed")?;
    parse_proposal(&text).map_err(anyhow::Error::msg)
}

/// The text of a side call's reply. A reply cut off at its output limit or
/// failed by the provider is an error that says so, never parsed as JSON.
fn reply_text(reply: &AssistantMessage, max_tokens: u64, failure: &str) -> anyhow::Result<String> {
    match reply.stop_reason {
        StopReason::Length => anyhow::bail!(
            "{failure}: the model hit its output limit ({max_tokens} tokens, {}/{})",
            reply.provider,
            reply.model
        ),
        StopReason::Error => anyhow::bail!(
            "{failure}: {}",
            reply.error_message.as_deref().unwrap_or("Unknown error")
        ),
        StopReason::Stop | StopReason::ToolUse | StopReason::Aborted => {}
    }
    Ok(reply
        .content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Apply a plan to the (re-read) harness state. `factory_enabled` is the
/// `factory.enabled` opt-in (default off), resolved by the caller
/// immediately before this call — after the planning request — so the
/// synchronous apply always decides on the current setting, never a
/// pre-request snapshot: while it is off, factory create/update edits
/// refuse with the one disabled message, the same gate the kernel-side
/// factory writers raise.
pub fn apply_refinement_plan(
    state: &mut HarnessState,
    plan: RefinementPlan,
    options: &RefineOptions,
    baseline_state: Option<HarnessState>,
    factory_enabled: bool,
) -> RefinementResult {
    let scope = plan.rollback_scope.unwrap_or(if options.global {
        HarnessScope::Global
    } else {
        HarnessScope::Local
    });
    apply_refinement_proposal(
        state,
        &plan.proposal,
        ApplyOptions {
            id: plan.id,
            rollback_of: plan.rollback_of,
            scope: Some(scope),
            baseline_state,
            factory_enabled,
        },
    )
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct AutoRefineReview {
    pub should_refine: bool,
    pub rationale: String,
    pub instructions: Option<String>,
}

pub struct AutoRefineReviewContext {
    pub reason: String,
    pub turns_since_last_review: u32,
}

fn parse_auto_refine_review(text: &str) -> anyhow::Result<AutoRefineReview> {
    let value = super::planner::extract_json_object(text).map_err(anyhow::Error::msg)?;
    let record = value.as_object().cloned().unwrap_or_default();
    Ok(AutoRefineReview {
        should_refine: record.get("shouldRefine") == Some(&serde_json::Value::Bool(true)),
        rationale: record
            .get("rationale")
            .and_then(|value| value.as_str())
            .unwrap_or("No rationale provided.")
            .to_string(),
        instructions: record
            .get("instructions")
            .and_then(|value| value.as_str())
            .map(std::string::ToString::to_string),
    })
}

/// The automatic /refine review gate.
///
/// # Errors
///
/// Error on a failed request build or LLM call, or an unparseable reply.
pub async fn review_auto_refine(
    messages: &[AgentMessage],
    state: &HarnessState,
    history: &[RefinementResult],
    model: &pa_types::ai::Model,
    context: &AutoRefineReviewContext,
    review_call: RefinerFn,
) -> anyhow::Result<AutoRefineReview> {
    let conversation_text = conversation_text(messages, 40_000);
    let build_prompt = |conversation: &str| -> String {
        [
            format!(
                "<trigger>\n{}; {} assistant turns since last auto-refine review\n</trigger>",
                context.reason, context.turns_since_last_review
            ),
            format!(
                "<current_harness_state>\n{}\n</current_harness_state>",
                overview_for_prompt(state)
            ),
            format!(
                "<refinement_history>\n{}\n</refinement_history>",
                history_for_prompt(history)
            ),
            format!("<conversation>\n{conversation}\n</conversation>"),
            "Return shouldRefine=true when the trajectory contains evidence useful to this session's future turns. Prefer local harness edits for current task progress, temporary blockers, and current-run coordination. Ask for global refinement only for durable cross-session lessons or explicitly project-qualified lessons likely to be reused in future sessions.".to_string(),
        ]
        .join("\n\n")
    };
    let (request_max_tokens, user_prompt) = refinement_request(
        model,
        AUTO_REFINE_REVIEW_SYSTEM_PROMPT,
        &conversation_text,
        &build_prompt,
        AUTO_REFINE_REVIEW_MAX_OUTPUT_TOKENS,
    )?;
    let mut request_model = model.clone();
    request_model.max_tokens = request_max_tokens.min(AUTO_REFINE_REVIEW_MAX_OUTPUT_TOKENS);
    let max_tokens = request_model.max_tokens;
    let reply = review_call(request_model, AUTO_REFINE_REVIEW_SYSTEM_PROMPT, user_prompt).await?;
    parse_auto_refine_review(&reply_text(
        &reply,
        max_tokens,
        "Auto-refine review failed",
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::ai::{AssistantContentBlock, TextContent};

    fn text_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: pa_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }
    }

    fn seam(text: &str) -> RefinerFn {
        let text = text.to_string();
        Box::new(move |_model, _system, _prompt| {
            let text = text;
            Box::pin(async move { Ok(text_message(&text)) })
        })
    }

    #[tokio::test]
    async fn review_and_plan_carry_their_own_system_prompts() {
        let model = test_model();
        // The review seam records its system prompt in a shared cell.
        let review_systems: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let review_recorder = std::sync::Arc::clone(&review_systems);
        let review_call: RefinerFn = Box::new(move |_model, system, _prompt| {
            review_recorder.lock().unwrap().push(system);
            Box::pin(async move {
                Ok(text_message(
                    r#"{"shouldRefine": false, "rationale": "no"}"#,
                ))
            })
        });
        let review = review_auto_refine(
            &[],
            &super::super::empty_harness_state(),
            &[],
            &model,
            &AutoRefineReviewContext {
                reason: "compact".to_string(),
                turns_since_last_review: 0,
            },
            review_call,
        )
        .await
        .unwrap();
        assert!(!review.should_refine);
        assert_eq!(
            *review_systems.lock().unwrap(),
            vec![AUTO_REFINE_REVIEW_SYSTEM_PROMPT]
        );
        let plan_systems: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let plan_recorder = std::sync::Arc::clone(&plan_systems);
        let reply = r#"{"summary":"s","edits":[]}"#.to_string();
        let plan_call: RefinerFn = Box::new(move |_model, system, _prompt| {
            plan_recorder.lock().unwrap().push(system);
            let reply = reply;
            Box::pin(async move { Ok(text_message(&reply)) })
        });
        let state = super::super::empty_harness_state();
        plan_refinement(
            &[],
            &state,
            &[],
            &model,
            &RefineOptions::default(),
            plan_call,
        )
        .await
        .unwrap();
        assert_eq!(
            *plan_systems.lock().unwrap(),
            vec![REFINEMENT_SYSTEM_PROMPT]
        );
    }

    /// A cut-off or failed reply reports its stop instead of a JSON parse
    /// error on its partial text.
    #[tokio::test]
    async fn a_cut_off_or_failed_reply_reports_why() {
        let stopped = |stop_reason: StopReason| -> RefinerFn {
            Box::new(move |_model, _system, _prompt| {
                Box::pin(async move {
                    Ok(AssistantMessage {
                        stop_reason,
                        error_message: Some("max_tokens is too large".to_string()),
                        ..text_message(r#"{"summary": "cut"#)
                    })
                })
            })
        };
        let (state, model) = (super::super::empty_harness_state(), test_model());
        let options = RefineOptions::default();
        let plan = plan_refinement(
            &[],
            &state,
            &[],
            &model,
            &options,
            stopped(StopReason::Length),
        );
        let ctx = AutoRefineReviewContext {
            reason: "checkpoint".to_string(),
            turns_since_last_review: 1,
        };
        let review = review_auto_refine(&[], &state, &[], &model, &ctx, stopped(StopReason::Error));
        assert_eq!(
            [
                plan.await.err().unwrap().to_string(),
                review.await.err().unwrap().to_string()
            ],
            [
                "Refinement failed: the model hit its output limit (8000 tokens, test/m)",
                "Auto-refine review failed: max_tokens is too large",
            ]
        );
    }

    #[test]
    fn refinement_ids_are_canonical() {
        let id = generate_refinement_id();
        assert!(id.starts_with("refine_"));
        assert!(id["refine_".len()..]
            .chars()
            .all(|char| char.is_ascii_digit()));
    }

    #[test]
    fn overview_and_history_sections() {
        let mut state = super::super::empty_harness_state();
        state
            .entries
            .get_mut(&RefinementKind::Memory)
            .unwrap()
            .insert(
                "m1".to_string(),
                super::super::HarnessEntry {
                    id: "m1".to_string(),
                    kind: RefinementKind::Memory,
                    title: "Fact".to_string(),
                    content: "builds are   green".to_string(),
                    path: "/m/m1".to_string(),
                    scope: Some(HarnessScope::Local),
                    reference: serde_json::Map::default(),
                    arguments: serde_json::Map::default(),
                    metadata: serde_json::Map::default(),
                    source: "test".to_string(),
                    created_at: String::new(),
                    updated_at: String::new(),
                    version: 0,
                },
            );
        let overview = overview_for_prompt(&state);
        assert!(overview.contains("memory: 1"));
        assert!(overview.contains("- [local:m1] Fact (/m/m1, v0): builds are green"));
        assert_eq!(history_for_prompt(&[]), "No prior refinement history.");
    }

    #[tokio::test]
    async fn plan_parses_proposal_and_rolls_back() {
        let state = super::super::empty_harness_state();
        let reply = r#"{"summary":"note it","rationale":"seen twice","expectedOutcome":"recall","edits":[{"action":"create","kind":"memory","id":"m2","title":"Note","content":"value"}]}"#;
        let plan = plan_refinement(
            &[],
            &state,
            &[],
            &test_model(),
            &RefineOptions::default(),
            seam(reply),
        )
        .await
        .unwrap();
        assert_eq!(plan.proposal.summary, "note it");
        assert_eq!(plan.proposal.edits.len(), 1);
        let mut history_state = state.clone();
        let result = apply_refinement_proposal(
            &mut history_state,
            &RefinementProposal {
                summary: "add".to_string(),
                ..Default::default()
            },
            ApplyOptions {
                id: "refine_target".to_string(),
                rollback_of: None,
                scope: Some(HarnessScope::Local),
                baseline_state: None,
                factory_enabled: false,
            },
        );
        let rollback = plan_refinement(
            &[],
            &state,
            &[result],
            &test_model(),
            &RefineOptions {
                rollback_id: Some("refine_target".to_string()),
                ..Default::default()
            },
            seam("{}"),
        )
        .await
        .unwrap();
        assert_eq!(rollback.rollback_of.as_deref(), Some("refine_target"));
        assert_eq!(rollback.proposal.edits.len(), 0); // the seeded result applied no edits, so nothing inverts
        let missing = plan_refinement(
            &[],
            &state,
            &[],
            &test_model(),
            &RefineOptions {
                rollback_id: Some("nope".to_string()),
                ..Default::default()
            },
            seam("{}"),
        )
        .await;
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn auto_refine_review_parses_verdict() {
        let state = super::super::empty_harness_state();
        let review = review_auto_refine(
            &[],
            &state,
            &[],
            &test_model(),
            &AutoRefineReviewContext {
                reason: "checkpoint".to_string(),
                turns_since_last_review: 4,
            },
            seam(r#"{"shouldRefine":true,"rationale":"pattern seen","instructions":"note the tactic"}"#),
        )
        .await
        .unwrap();
        assert!(review.should_refine);
        assert_eq!(review.rationale, "pattern seen");
        assert_eq!(review.instructions.as_deref(), Some("note the tactic"));
        let rejected = review_auto_refine(
            &[],
            &state,
            &[],
            &test_model(),
            &AutoRefineReviewContext {
                reason: "checkpoint".to_string(),
                turns_since_last_review: 1,
            },
            seam(r#"{"shouldRefine":false}"#),
        )
        .await
        .unwrap();
        assert!(!rejected.should_refine);
        assert_eq!(rejected.rationale, "No rationale provided.");
        assert_eq!(rejected.instructions, None);
    }

    fn test_model() -> pa_types::ai::Model {
        pa_types::ai::Model {
            id: "test".to_string(),
            name: "test".to_string(),
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            base_url: "https://example.invalid".to_string(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            cost: pa_types::ai::ModelCost {
                input: 0.0.into(),
                output: 0.0.into(),
                cache_read: 0.0.into(),
                cache_write: 0.0.into(),
            },
            context_window: 100_000,
            max_tokens: 8_000,
            max_tokens_explicit: false,
            featured: None,
            serving: None,
            headers: None,
            compat: None,
        }
    }

    fn user_msg(text: &str) -> AgentMessage {
        AgentMessage::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn assistant_with_calls(prose: &str, calls: &[(&str, &str, &str)]) -> AgentMessage {
        let mut blocks: Vec<pa_types::ai::AssistantContentBlock> = Vec::new();
        if !prose.is_empty() {
            blocks.push(pa_types::ai::AssistantContentBlock::Text(
                pa_types::ai::TextContent {
                    text: prose.to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            ));
        }
        for (id, name, arg) in calls {
            let mut arguments = serde_json::Map::new();
            arguments.insert("value".to_string(), serde_json::json!(*arg));
            blocks.push(pa_types::ai::AssistantContentBlock::ToolCall(
                pa_types::ai::ToolCall {
                    id: (*id).to_string(),
                    name: (*name).to_string(),
                    arguments,
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                },
            ));
        }
        AgentMessage::Assistant(pa_types::ai::AssistantMessage {
            content: blocks,
            api: "openai-completions".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: pa_types::ai::Usage::default(),
            stop_reason: pa_types::ai::StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn tool_result_msg(id: &str, name: &str, body: &str) -> AgentMessage {
        AgentMessage::ToolResult(pa_types::ai::ToolResultMessage {
            tool_call_id: id.to_string(),
            tool_name: name.to_string(),
            content: vec![pa_types::ai::UserContentBlock::Text(
                pa_types::ai::TextContent {
                    text: body.to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            details: None,
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn baseline(messages: &[AgentMessage], cap: usize) -> String {
        let serialized = crate::session_engine::compaction_utils::serialize_conversation(messages);
        let chars: Vec<char> = serialized.chars().collect();
        if chars.len() <= cap {
            serialized
        } else {
            chars[chars.len() - cap..].iter().collect()
        }
    }

    #[test]
    fn conversation_text_matches_the_full_serializer_byte_for_byte() {
        // A conversation whose tail crosses tool-call boundaries and whose
        // kept window spans multiple message types, so the reverse walk
        // must line up tool-call indices with the forward walk's output.
        let mut messages: Vec<AgentMessage> = Vec::new();
        for turn in 0..30 {
            messages.push(user_msg(&format!("question {turn}")));
            let call_id = format!("tc{turn}");
            messages.push(assistant_with_calls(
                &format!("thinking about {turn}"),
                &[(&call_id, "edit", "payload")],
            ));
            messages.push(tool_result_msg(&call_id, "edit", &format!("result {turn}")));
        }
        for cap in [0_usize, 10, 80, 400, 2_000, 1_000_000] {
            let expected = baseline(&messages, cap);
            let actual = conversation_text(&messages, cap);
            assert_eq!(
                actual.chars().count(),
                expected.chars().count(),
                "cap={cap}: char length mismatch",
            );
            assert_eq!(actual, expected, "cap={cap}");
        }
    }

    #[test]
    fn conversation_text_handles_unresolved_tool_results() {
        // A tool result whose call id was never emitted must fall back to
        // the name-only label, both in the forward and reverse walks.
        let messages = vec![
            user_msg("start"),
            tool_result_msg("dangling", "edit", "lonely result"),
            assistant_with_calls("mid", &[("tc1", "edit", "arg")]),
            tool_result_msg("tc1", "edit", "paired result"),
        ];
        let expected = baseline(&messages, 1_000);
        let actual = conversation_text(&messages, 1_000);
        assert_eq!(actual, expected);
    }

    #[test]
    fn planner_request_marks_truncated_previews_and_supplies_full_editable_entries() {
        let mut state = super::super::empty_harness_state();
        let long_local = format!("LOCAL-HEAD-{}-LOCAL-TAIL", "L".repeat(9_400));
        let long_global = format!("GLOBAL-HEAD-{}-GLOBAL-TAIL", "G".repeat(500));
        let short_local = "Short local note.".to_string();
        let mk = |id: &str, content: String, scope: HarnessScope| super::super::HarnessEntry {
            id: id.to_string(),
            kind: RefinementKind::Memory,
            title: id.to_string(),
            content,
            path: "general".to_string(),
            scope: Some(scope),
            reference: serde_json::Map::default(),
            arguments: serde_json::Map::default(),
            metadata: serde_json::Map::default(),
            source: "agent".to_string(),
            created_at: "2026-12-23T00:00:00.000Z".to_string(),
            updated_at: "2026-12-23T00:00:00.000Z".to_string(),
            version: 1,
        };
        let memories = state.entries.entry(RefinementKind::Memory).or_default();
        memories.insert(
            "long_local".to_string(),
            mk("long_local", long_local.clone(), HarnessScope::Local),
        );
        memories.insert(
            "short_local".to_string(),
            mk("short_local", short_local, HarnessScope::Local),
        );
        memories.insert(
            "long_global".to_string(),
            mk("long_global", long_global, HarnessScope::Global),
        );

        let overview = overview_for_prompt(&state);
        assert!(overview.contains(&format!(
            "...[truncated, {} chars total]",
            long_local.chars().count()
        )));
        assert!(overview.contains("short_local (general, v1): Short local note."));
        assert!(!overview.contains("Short local note....[truncated"));

        let messages = vec![AgentMessage::Assistant(text_message("turn"))];
        let local_req = planner_request(
            &messages,
            &state,
            &[],
            &test_model(),
            &RefineOptions::default(),
        )
        .unwrap();
        assert!(local_req
            .user_prompt
            .contains("<editable_harness_entries_full>\n"));
        assert!(local_req.user_prompt.contains("LOCAL-TAIL"));
        assert!(!local_req.user_prompt.contains("GLOBAL-TAIL"));

        let global_req = planner_request(
            &messages,
            &state,
            &[],
            &test_model(),
            &RefineOptions {
                global: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(global_req
            .user_prompt
            .contains("<editable_harness_entries_full>\n"));
        assert!(global_req.user_prompt.contains("GLOBAL-TAIL"));
        assert!(!global_req.user_prompt.contains("LOCAL-TAIL"));

        let mut small_state = super::super::empty_harness_state();
        small_state
            .entries
            .entry(RefinementKind::Memory)
            .or_default()
            .insert(
                "tiny".to_string(),
                mk("tiny", "tiny".to_string(), HarnessScope::Local),
            );
        let small_req = planner_request(
            &messages,
            &small_state,
            &[],
            &test_model(),
            &RefineOptions::default(),
        )
        .unwrap();
        assert!(!small_req
            .user_prompt
            .contains("<editable_harness_entries_full>\n"));

        let mut huge_state = super::super::empty_harness_state();
        huge_state
            .entries
            .entry(RefinementKind::Memory)
            .or_default()
            .insert(
                "huge".to_string(),
                mk("huge", "H".repeat(40_000), HarnessScope::Local),
            );
        let huge_req = planner_request(
            &messages,
            &huge_state,
            &[],
            &test_model(),
            &RefineOptions::default(),
        )
        .unwrap();
        assert!(huge_req
            .user_prompt
            .contains("omitted: 40000 chars exceeds prompt budget"));

        // Factory entry with short content and large arguments must be marked and included in full.
        let mut factory_state = super::super::empty_harness_state();
        let mut factory_args = serde_json::Map::new();
        factory_args.insert(
            "machine".to_string(),
            serde_json::json!({ "spec": "F".repeat(600), "tail": "FACTORY-SPEC-TAIL" }),
        );
        let mut factory_entry = mk(
            "deploy_flow",
            "Short factory summary".to_string(),
            HarnessScope::Local,
        );
        factory_entry.kind = RefinementKind::Factory;
        factory_entry.arguments = factory_args;
        factory_state
            .entries
            .entry(RefinementKind::Factory)
            .or_default()
            .insert("deploy_flow".to_string(), factory_entry);
        let factory_overview = overview_for_prompt(&factory_state);
        assert!(factory_overview.contains("...[truncated,"));
        let factory_req = planner_request(
            &messages,
            &factory_state,
            &[],
            &test_model(),
            &RefineOptions::default(),
        )
        .unwrap();
        assert!(factory_req.user_prompt.contains("FACTORY-SPEC-TAIL"));

        // Total <editable_harness_entries_full> size never exceeds the budget even with many oversized entries.
        let mut many_huge = super::super::empty_harness_state();
        for idx in 0..50 {
            many_huge
                .entries
                .entry(RefinementKind::Memory)
                .or_default()
                .insert(
                    format!("huge_{idx:02}"),
                    mk(
                        &format!("huge_{idx:02}"),
                        "Z".repeat(40_000),
                        HarnessScope::Local,
                    ),
                );
        }
        let capped = editable_entries_for_prompt(&many_huge, HarnessScope::Local, 1_024).unwrap();
        assert!(capped.len() <= 1_024, "budget exceeded: {}", capped.len());
        assert!(
            capped.contains("more truncated editable entries omitted for prompt budget"),
            "omission summary must always fit within reserved budget: {capped}"
        );
    }
}
