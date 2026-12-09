use pa_types::ai::{TextContent, UserContent, UserContentBlock};
use pa_types::session::{AgentMessage, FileEntry};

use super::compaction::{estimate_context_tokens, find_cut_point, CutPointResult};
use super::compaction_exec;
use super::compaction_exec::{
    add_assistant_usage, build_summarization_request, build_turn_prefix_request,
    compaction_entry_for, complete_summary_call, details_for, file_ops_block, split_summary,
    summed_usage, CompactionDetails, CompactionResult, SummaryDeltaSink, SummarySlice,
    NO_PRIOR_HISTORY,
};
use super::compaction_utils;
use crate::session::manager::SessionManager;

mod summarization;
pub(crate) use summarization::summarizer_request_tokens;
use summarization::{
    estimate_summary_request_tokens, history_summary_completion_budget,
    turn_prefix_summary_completion_budget,
};

mod recent_state_anchor;

mod prepare;
pub use prepare::{compute_cut, prepare_compaction, CompactSkip, CompactionPreparation};

#[cfg(test)]
use super::{compaction, harness_digest, messages, session_message_to_loop};
#[cfg(test)]
mod tests;

pub struct CompactOptions<'a> {
    pub model: pa_types::ai::Model,
    pub api_key: Option<String>,
    pub custom_instructions: Option<&'a str>,
    pub settings: super::compaction::CompactionSettings,
    pub abort: Option<&'a pa_agent::abort::AbortSignal>,
    pub harness_digest: Option<super::harness_digest::HarnessDigestInputs>,
    pub auxiliary: Option<&'a super::auxiliary_model::AuxiliaryModelContext>,
    pub summary_delta: Option<SummaryDeltaSink>,
    pub semantic_edges: Option<std::sync::Arc<super::semantic_edges::SemanticEdgeRecorder>>,
}

fn message_from_entry(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => match message {
            AgentMessage::ToolResult(_) => None,
            _ => Some(message.clone()),
        },
        FileEntry::CustomMessage { payload, .. } => {
            if payload.custom_type == "harness_digest"
                || payload.custom_type == super::ipython_state::IPYTHON_STATE_CUSTOM_TYPE
            {
                return None;
            }
            Some(AgentMessage::Custom(pa_types::session::CustomMessage {
                custom_type: payload.custom_type.clone(),
                content: payload.content.clone(),
                display: payload.display,
                details: payload.details.clone(),
                timestamp: crate::session::timestamp_to_millis(entry.timestamp()),
                rest: serde_json::Map::default(),
            }))
        }
        FileEntry::BranchSummary { payload, .. } => Some(AgentMessage::BranchSummary(
            pa_types::session::BranchSummaryMessage {
                summary: payload.summary.clone(),
                from_id: payload.from_id.clone(),
                timestamp: crate::session::timestamp_to_millis(entry.timestamp()),
            },
        )),
        _ => None,
    }
}

fn context_tokens(entries: &[FileEntry], leaf_id: Option<&str>) -> u64 {
    let context = crate::session::build_session_context(entries, leaf_id);
    estimate_context_tokens(&context.messages).tokens
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompactRun {
    pub result: CompactionResult,
    pub entry: pa_types::session::CompactionEntry,
    pub duration_ms: u64,
    pub ipython_state: Option<pa_types::session::CustomMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CompactOutcome {
    Ran(Box<CompactRun>),
    Skipped(&'static str),
}

pub(crate) struct CompactionAttempt {
    session_id: String,
    prefix_leaf: Option<String>,
    cut: CutPointResult,
    previous_summary: Option<String>,
    recent_state_anchor: Option<String>,
    pub(crate) history: Vec<AgentMessage>,
    pub(crate) turn_prefix_messages: Vec<AgentMessage>,
    tokens_before: u64,
    details: CompactionDetails,
    first_kept_entry: String,
    semantic_compaction: Option<super::semantic_edges::SemanticCompaction>,
}

pub(crate) struct PreparedCompaction {
    pub(crate) result: CompactionResult,
    pub(crate) entry: pa_types::session::CompactionEntry,
}

#[derive(Default)]
pub(crate) struct SummaryBill(std::sync::Mutex<Option<super::model_usage::ModelUsage>>);

impl SummaryBill {
    fn add(&self, model: &pa_types::ai::Model, usage: Option<&pa_types::ai::Usage>) {
        let Some(usage) = usage else {
            return;
        };
        let mut spent = self.0.lock().expect("summary bill lock");
        if let Some(spent) = spent.as_mut() {
            add_assistant_usage(&mut spent.usage, usage);
        } else {
            *spent = super::model_usage::ModelUsage::new(
                "compaction_discarded",
                &model.provider,
                &model.id,
                *usage,
            );
        }
    }

    pub(crate) fn take(&self) -> Option<super::model_usage::ModelUsage> {
        self.0.lock().expect("summary bill lock").take()
    }
}

pub(crate) fn prepare_attempt(
    session: &SessionManager,
    options: &CompactOptions<'_>,
) -> Result<CompactionAttempt, CompactSkip> {
    let entries = session.retained_entries().to_vec();
    let prefix_leaf = session.get_leaf_id().map(str::to_string);
    let preparation = prepare_compaction(&entries, options.settings.keep_recent_tokens)?;
    let semantic_compaction = options
        .semantic_edges
        .as_ref()
        .map(|recorder| recorder.begin_compaction(options.abort));
    let cut = preparation.cut;
    let previous_summary = preparation.previous_summary;
    let recent_state_anchor = preparation.recent_state_anchor;
    let first_kept_entry = entries
        .get(cut.first_kept_entry_index)
        .and_then(|entry| entry.id())
        .unwrap_or_default()
        .to_string();

    let history_end = if cut.is_split_turn {
        cut.turn_start_index.unwrap_or(cut.first_kept_entry_index)
    } else {
        cut.first_kept_entry_index
    };
    let history: Vec<AgentMessage> = entries[preparation.boundary_start..history_end]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    let turn_prefix_messages: Vec<AgentMessage> = entries[history_end..cut.first_kept_entry_index]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    super::compaction_trace::trace(
        "compact.cut_prepared",
        &serde_json::json!({
            "entries": entries.len(),
            "firstKeptEntryIndex": cut.first_kept_entry_index,
            "isSplitTurn": cut.is_split_turn,
            "historyMessages": history.len(),
            "turnPrefixMessages": turn_prefix_messages.len(),
        }),
    );
    let tokens_before = context_tokens(&entries, session.get_leaf_id());
    super::compaction_trace::trace(
        "compact.tokens_before_computed",
        &serde_json::json!({ "tokensBefore": tokens_before }),
    );
    let prev_compaction_index = entries[..cut.first_kept_entry_index]
        .iter()
        .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }));
    let mut file_op_messages = history.clone();
    file_op_messages.extend(turn_prefix_messages.iter().cloned());
    let details: CompactionDetails =
        details_for(&file_op_messages, &entries, prev_compaction_index);
    Ok(CompactionAttempt {
        session_id: session.get_session_id().to_string(),
        prefix_leaf,
        cut,
        previous_summary,
        recent_state_anchor,
        history,
        turn_prefix_messages,
        tokens_before,
        details,
        first_kept_entry,
        semantic_compaction,
    })
}

#[allow(clippy::too_many_arguments)]
async fn summary_call_with_retry(
    bill: &SummaryBill,
    compaction: Option<&super::semantic_edges::SemanticCompaction>,
    summary_headers: Option<std::collections::BTreeMap<String, String>>,
    model: &pa_types::ai::Model,
    session_id: &str,
    api_key: Option<String>,
    max_tokens: u64,
    mut request: Vec<AgentMessage>,
    on_delta: Option<SummaryDeltaSink>,
    failure: &'static str,
) -> anyhow::Result<SummarySlice> {
    let first =
        super::semantic_edges::summary_slice_call(compaction, summary_headers.clone(), |headers| {
            complete_summary_call(
                model,
                session_id,
                api_key.clone(),
                headers,
                max_tokens,
                request.clone(),
                on_delta.clone(),
                failure,
            )
        })
        .await?;
    bill.add(model, first.usage.as_ref());
    if !first.truncated {
        return Ok(first);
    }
    super::compaction_trace::trace("compact.summarizer_retry", &serde_json::Value::Null);
    if let Some(AgentMessage::User(user)) = request.first_mut() {
        if let UserContent::Blocks(blocks) = &mut user.content {
            blocks.push(UserContentBlock::Text(TextContent {
                text: super::compaction::SHORTER_SUMMARY_INSTRUCTION.to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            }));
        }
    }
    let retry = super::semantic_edges::summary_slice_call(compaction, summary_headers, |headers| {
        complete_summary_call(
            model, session_id, api_key, headers, max_tokens, request, None, failure,
        )
    })
    .await?;
    bill.add(model, retry.usage.as_ref());
    let mut usage = first.usage.unwrap_or_default();
    if let Some(retry_usage) = &retry.usage {
        add_assistant_usage(&mut usage, retry_usage);
    }
    let summary = if retry.truncated {
        format!(
            "{}\n\n{}",
            super::compaction::SUMMARY_TRUNCATED_MARKER,
            retry.summary
        )
    } else {
        retry.summary
    };
    Ok(SummarySlice {
        summary,
        usage: Some(usage),
        truncated: retry.truncated,
    })
}

pub(crate) async fn summarize_attempt(
    attempt: &CompactionAttempt,
    options: &CompactOptions<'_>,
    bill: &SummaryBill,
) -> anyhow::Result<PreparedCompaction> {
    pa_agent::abort::throw_if_aborted_signal(options.abort)?;

    let (model, api_key, summary_headers) = match options.auxiliary {
        Some(context) => {
            let required = estimate_summary_request_tokens(
                &attempt.history,
                &attempt.turn_prefix_messages,
                attempt.cut.is_split_turn,
                attempt.previous_summary.as_deref(),
                attempt.recent_state_anchor.as_deref(),
                options.custom_instructions,
                options.settings.reserve_tokens,
            );
            let join = {
                let context = context.clone();
                let session_model = options.model.clone();
                let session_api_key = options.api_key.clone();
                tokio::task::spawn_blocking(move || {
                    super::auxiliary_model::resolve_auxiliary_model(
                        &context,
                        "compaction summary",
                        &session_model,
                        session_api_key.as_deref(),
                        Some(required),
                    )
                })
            };
            let routed = join.await.unwrap_or_else(|_| {
                super::auxiliary_model::session_fallback_with_headers(
                    context,
                    &options.model,
                    options.api_key.clone(),
                )
            });
            (routed.model, routed.api_key, routed.headers)
        }
        None => (options.model.clone(), options.api_key.clone(), None),
    };
    let history_max_tokens = history_summary_completion_budget(options.settings.reserve_tokens);
    let turn_prefix_max_tokens =
        turn_prefix_summary_completion_budget(options.settings.reserve_tokens);
    super::compaction_trace::trace(
        "compact.summarizer_request",
        &serde_json::json!({
            "historyMaxTokens": history_max_tokens,
            "turnPrefixMaxTokens": turn_prefix_max_tokens,
        }),
    );
    let history_call = async {
        if attempt.cut.is_split_turn
            && !attempt.turn_prefix_messages.is_empty()
            && attempt.history.is_empty()
        {
            if let Some(sink) = options.summary_delta.as_ref() {
                sink(NO_PRIOR_HISTORY);
            }
            super::compaction_trace::trace(
                "compact.summarizer_no_history",
                &serde_json::Value::Null,
            );
            return Ok(SummarySlice {
                summary: NO_PRIOR_HISTORY.to_string(),
                usage: None,
                truncated: false,
            });
        }
        let request = build_summarization_request(
            &attempt.history,
            options.custom_instructions,
            attempt.previous_summary.as_deref(),
            attempt.recent_state_anchor.as_deref(),
            options.settings.reserve_tokens,
        );
        summary_call_with_retry(
            bill,
            attempt.semantic_compaction.as_ref(),
            summary_headers.clone(),
            &model,
            &attempt.session_id,
            api_key.clone(),
            history_max_tokens,
            request,
            options.summary_delta.clone(),
            "Summarization failed",
        )
        .await
    };
    let turn_prefix_call = async {
        if !attempt.cut.is_split_turn || attempt.turn_prefix_messages.is_empty() {
            return Ok::<Option<SummarySlice>, anyhow::Error>(None);
        }
        let request = build_turn_prefix_request(&attempt.turn_prefix_messages);
        let slice = summary_call_with_retry(
            bill,
            attempt.semantic_compaction.as_ref(),
            summary_headers.clone(),
            &model,
            &attempt.session_id,
            api_key.clone(),
            turn_prefix_max_tokens,
            request,
            None,
            "Turn prefix summarization failed",
        )
        .await?;
        Ok(Some(slice))
    };
    let (history_slice, turn_prefix_slice) = tokio::join!(history_call, turn_prefix_call);
    let history_slice = history_slice?;
    let turn_prefix_slice = turn_prefix_slice?;
    super::compaction_trace::trace(
        "compact.summarizer_resolved",
        &serde_json::json!({
            "summaryBytes": history_slice.summary.len()
                + turn_prefix_slice
                    .as_ref()
                    .map_or(0, |slice| slice.summary.len()),
        }),
    );

    if options
        .abort
        .is_some_and(pa_agent::abort::AbortSignal::is_aborted)
    {
        return Err(pa_agent::abort::aborted_error());
    }

    if let Some(sink) = options.summary_delta.as_ref() {
        let mut remainder = match &turn_prefix_slice {
            Some(prefix) => split_summary("", &prefix.summary),
            None => String::new(),
        };
        remainder.push_str(&file_ops_block(
            &attempt.details.read_files,
            &attempt.details.modified_files,
        ));
        if !remainder.is_empty() {
            sink(&remainder);
        }
    }
    let mut summary = match &turn_prefix_slice {
        Some(prefix) => split_summary(&history_slice.summary, &prefix.summary),
        None => history_slice.summary.clone(),
    };
    summary.push_str(&file_ops_block(
        &attempt.details.read_files,
        &attempt.details.modified_files,
    ));
    let mut slices = vec![history_slice];
    if let Some(prefix) = turn_prefix_slice {
        slices.push(prefix);
    }
    let result = CompactionResult {
        summary,
        first_kept_entry_id: attempt.first_kept_entry.clone(),
        tokens_before: attempt.tokens_before,
        usage: summed_usage(&slices),
    };
    let (harness_digest, harness_state_fingerprint) = options
        .harness_digest
        .as_ref()
        .map(|inputs| {
            let render =
                super::harness_digest::HarnessDigestInputs::render_with_fingerprint(inputs);
            (Some(render.digest), Some(render.state_fingerprint))
        })
        .unwrap_or_default();
    super::compaction_trace::trace(
        "compact.digest_rendered",
        &serde_json::json!({ "digest": harness_digest.is_some() }),
    );
    let entry = compaction_entry_for(
        &result,
        &attempt.details,
        options.custom_instructions,
        harness_digest,
        harness_state_fingerprint,
    );
    Ok(PreparedCompaction { result, entry })
}

pub(crate) fn commit_attempt(
    session: &mut SessionManager,
    attempt: &mut CompactionAttempt,
    prepared: &PreparedCompaction,
    abort: Option<&pa_agent::abort::AbortSignal>,
) -> anyhow::Result<bool> {
    pa_agent::abort::throw_if_aborted_signal(abort)?;
    if !session.compaction_prefix_intact(attempt.prefix_leaf.as_deref()) {
        return Ok(false);
    }
    if let Some(compaction) = attempt.semantic_compaction.as_mut() {
        compaction.commit();
    }
    session.append_compaction(prepared.entry.clone())?;
    super::compaction_trace::trace(
        "compact.entry_appended",
        &serde_json::json!({
            "firstKeptEntryId": attempt.first_kept_entry,
            "persisted": session.is_persisted(),
        }),
    );
    Ok(true)
}

#[must_use]
pub fn rebuilt_context_after_compaction(session: &SessionManager) -> Vec<AgentMessage> {
    session.active_context().messages
}
